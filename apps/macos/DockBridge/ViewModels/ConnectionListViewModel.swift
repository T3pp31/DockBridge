import AppKit
import Combine
import Foundation

@MainActor
final class ConnectionListViewModel: ObservableObject {
    @Published private(set) var profiles: [ConnectionProfile] = []
    /// Profile awaiting delete confirmation (non-nil while the dialog is shown).
    @Published var confirmDeleteProfile: ConnectionProfile? = nil
    @Published var selectedProfileID: UUID?
    @Published var searchText = ""
    @Published var errorMessage: String?
    @Published var importResultMessage: String?
    @Published var showRootWarning = false
    @Published var showRsaKeyWarning = false
    @Published var showEndpointChangeWarning = false
    @Published var showInitialTrustConfirmation = false
    @Published var showNewProfileTrustConfirmation = false
    @Published var pendingConnectProfile: ConnectionProfile?
    @Published var pendingEndpointChange: ProfileEndpointChange?
    @Published var pendingExternalSFTPRequest: ExternalSFTPRequest?

    struct ExternalSFTPRequest: Identifiable, Equatable {
        let profile: ConnectionProfile
        let isNewProfile: Bool

        var id: UUID { profile.id }
    }

    private let store: ConnectionStore
    private let keychain: any ProfileCredentialStoring
    private let bridge: RustBridgeService
    private let bookmarkService: SecurityScopedBookmarkService
    /// Session-only form credentials. They are never serialized to a profile
    /// and are cleared after the consuming connect attempt, on disconnect,
    /// when the profile is deleted, and after a successful Keychain save.
    private typealias TransientCredentialPair = (password: SensitiveString?, passphrase: SensitiveString?)

    private var transientCredentials: [UUID: TransientCredentialPair] = [:]

    private let rsaKeyInspector: @Sendable (
        ConnectionProfile,
        any ProfileCredentialStoring,
        SecurityScopedBookmarkService
    ) -> Bool?
    private let onRsaInspectionCompleted: ((Bool?) -> Void)?
    private var pendingEndpointChanges: [ProfileEndpointChange] = []
    private var endpointWarningAfterError: ProfileEndpointChange?
    private var pendingInitialTrustProfiles: [ConnectionProfile] = []
    private var pendingNewProfileTrustProfiles: [ConnectionProfile] = []
    private var rootWarningAcknowledged = false
    private var rsaWarningAcknowledged = false
    private var connectRequestGeneration = 0
    private var inFlightConnectCounts: [UUID: Int] = [:]
    private var deletedProfileIDs: Set<UUID> = []
    private var cancellables = Set<AnyCancellable>()

    var isConnected: Bool { bridge.isConnected }
    var connectionStatus: ConnectionStatus { bridge.connectionStatus }
    var connectedProfileID: UUID? { bridge.connectedProfileID }

    // The bridge rejects disconnecting a session while it is being established.
    // Share this availability rule across toolbar and context-menu actions.
    var canDisconnect: Bool { connectionStatus.isConnected }

    func isActiveProfile(_ profile: ConnectionProfile) -> Bool {
        // Active bridge session (connected or connecting). Used for context-menu
        // Connect/Disconnect and row indicators.
        connectedProfileID == profile.id
            && (connectionStatus.isConnected || connectionStatus.isConnecting)
    }

    func canDeleteProfile(_ profile: ConnectionProfile) -> Bool {
        // Active sessions and pending/in-flight connections (pre-connect
        // warnings, async RSA inspection, credential prompts, and queued
        // connect tasks) must protect their profile from deletion (#783, #1452).
        if isActiveProfile(profile) {
            return false
        }
        if pendingConnectProfile?.id == profile.id {
            return false
        }
        if pendingCredentialPrompt?.profile.id == profile.id {
            return false
        }
        return (inFlightConnectCounts[profile.id] ?? 0) == 0
    }

    private func beginInFlightConnect(for profileID: UUID) {
        let previous = inFlightConnectCounts[profileID] ?? 0
        if previous == 0 {
            objectWillChange.send()
        }
        inFlightConnectCounts[profileID] = previous + 1
    }

    private func endInFlightConnect(for profileID: UUID) {
        guard let previous = inFlightConnectCounts[profileID] else { return }
        if previous <= 1 {
            objectWillChange.send()
            inFlightConnectCounts.removeValue(forKey: profileID)
        } else {
            inFlightConnectCounts[profileID] = previous - 1
        }
    }

    private func setTransientCredentials(password: String?, passphrase: String?, for profileID: UUID) {
        clearTransientCredentials(for: profileID)
        transientCredentials[profileID] = (
            password: password.map(makeSensitiveString),
            passphrase: passphrase.map(makeSensitiveString)
        )
    }

    private func makeSensitiveString(_ value: String) -> SensitiveString {
        let secret = SensitiveString()
        secret.text = value
        return secret
    }

    private func clearTransientCredentials(for profileID: UUID) {
        guard let credentials = transientCredentials.removeValue(forKey: profileID) else { return }
        credentials.password?.clear()
        credentials.passphrase?.clear()
    }

    private func clearTransientCredentials(
        for profileID: UUID,
        matching expected: (password: SensitiveString?, passphrase: SensitiveString?)
    ) {
        guard let current = transientCredentials[profileID],
              isSameSecret(current.password, expected.password),
              isSameSecret(current.passphrase, expected.passphrase) else { return }
        clearTransientCredentials(for: profileID)
    }

    private func isSameSecret(_ lhs: SensitiveString?, _ rhs: SensitiveString?) -> Bool {
        switch (lhs, rhs) {
        case (.none, .none):
            return true
        case let (.some(left), .some(right)):
            return left === right
        default:
            return false
        }
    }

    var filteredProfiles: [ConnectionProfile] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else { return profiles }
        return profiles.filter { profile in
            profile.displayName.localizedCaseInsensitiveContains(query)
                || profile.endpointLabel.localizedCaseInsensitiveContains(query)
                || profile.host.localizedCaseInsensitiveContains(query)
        }
    }

    init(
        store: ConnectionStore = .shared,
        keychain: any ProfileCredentialStoring = KeychainService.shared,
        bookmarkService: SecurityScopedBookmarkService = .shared,
        bridge: RustBridgeService,
        rsaKeyInspector: @escaping @Sendable (
            ConnectionProfile,
            any ProfileCredentialStoring,
            SecurityScopedBookmarkService
        ) -> Bool? = ConnectionListViewModel.inspectRsa,
        onRsaInspectionCompleted: ((Bool?) -> Void)? = nil
    ) {
        self.store = store
        self.keychain = keychain
        self.bookmarkService = bookmarkService
        self.bridge = bridge
        self.rsaKeyInspector = rsaKeyInspector
        self.onRsaInspectionCompleted = onRsaInspectionCompleted

        bridge.objectWillChange
            .sink { [weak self] _ in
                self?.objectWillChange.send()
            }
            .store(in: &cancellables)
    }

    func load() {
        do {
            let result = try store.loadProfilesWithEndpointCheck()
            profiles = result.profiles
            deletedProfileIDs.subtract(result.profiles.map(\.id))
            if selectedProfileID == nil {
                selectedProfileID = profiles.first?.id
            }
            if !result.endpointChanges.isEmpty {
                pendingEndpointChanges = result.endpointChanges
                presentNextEndpointChangeWarning()
            } else if !result.pendingInitialTrust.isEmpty {
                pendingInitialTrustProfiles = result.pendingInitialTrust
                showInitialTrustConfirmation = true
            } else if !result.pendingNewProfileTrust.isEmpty {
                pendingNewProfileTrustProfiles = result.pendingNewProfileTrust
                showNewProfileTrustConfirmation = true
            }
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    /// Imports connection profiles from an OpenSSH `~/.ssh/config` file the
    /// user selects (sandbox requires an explicit picker). Only plain `Host`
    /// aliases with a `HostName` are imported; wildcards are skipped.
    func importFromSSHConfig() async {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.prompt = String(localized: "Import")
        guard panel.runModal() == .OK, let url = panel.url else { return }

        let readResult = await BlockingWork.run(priority: .userInitiated) {
            () -> (contents: String?, error: String?) in
            do {
                return (contents: try String(contentsOf: url, encoding: .utf8), error: nil)
            } catch {
                return (contents: nil, error: error.localizedDescription)
            }
        }

        guard let contents = readResult.contents else {
            let format = String(localized: "Could not read SSH config file: %@")
            errorMessage = String(
                format: format,
                readResult.error ?? String(localized: "Unknown error")
            )
            return
        }
        importSSHConfig(contents: contents)
    }

    /// Parses and persists imported profiles. Kept separate from the file
    /// picker so duplicate handling and result reporting can be unit tested.
    func importSSHConfig(contents: String) {
        errorMessage = nil
        importResultMessage = nil

        let hosts = SSHConfigParser.parse(contents)
        guard !hosts.isEmpty else {
            errorMessage = String(localized: "No importable Host blocks found. Match and Include sections are not expanded.")
            return
        }

        let imported = SSHConfigParser.toProfiles(hosts)
        var updated = profiles
        var knownNames = Set(profiles.map { normalizedProfileName($0.name) })
        var added: [ConnectionProfile] = []
        var skipped: [String] = []
        for profile in imported {
            // Skip aliases that already exist (re-importing the same config
            // or an alias colliding with a manual/imported profile must not
            // duplicate). OpenSSH host aliases are compared case-insensitively.
            let normalizedName = normalizedProfileName(profile.name)
            guard !knownNames.contains(normalizedName) else {
                skipped.append(profile.name)
                continue
            }
            knownNames.insert(normalizedName)
            updated.append(profile)
            added.append(profile)
        }

        guard !added.isEmpty else {
            let format = String(localized: "No profiles were imported; all %lld host alias(es) already exist.")
            importResultMessage = String(format: format, Int64(skipped.count))
            return
        }

        do {
            try store.saveProfiles(updated)
            profiles = updated
            selectedProfileID = added.first?.id

            var resultParts = [
                String(
                    format: String(localized: "Imported %lld profile(s)."),
                    Int64(added.count)
                ),
            ]
            if let firstSkipped = skipped.first {
                resultParts.append(String(
                    format: String(localized: "Skipped %lld existing alias(es), including %@."),
                    Int64(skipped.count),
                    firstSkipped
                ))
            }
            let privateKeyCount = added.filter { $0.authType == .privateKey }.count
            if privateKeyCount > 0 {
                resultParts.append(String(
                    format: String(localized: "Open each of the %lld private-key profile(s) and use Browse… to grant file access."),
                    Int64(privateKeyCount)
                ))
            }
            importResultMessage = resultParts.joined(separator: " ")
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func normalizedProfileName(_ name: String) -> String {
        name.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    }

    func save(_ profile: ConnectionProfile, password: String?, passphrase: String?, saveSecrets: Bool = true) {
        errorMessage = nil
        if profile.requiresPrivateKeyBookmark, !profile.hasPrivateKeyBookmark {
            errorMessage = String(localized: "Select the private key with Browse…. A security-scoped bookmark is required.")
            return
        }

        do {
            profiles = try store.upsert(profile)
            deletedProfileIDs.remove(profile.id)
            selectedProfileID = profile.id
        } catch {
            errorMessage = error.localizedDescription
            return
        }

        // When Keychain storage is disabled, skip all secret operations so
        // typed credentials are used only for the current session (issue #782).
        guard saveSecrets else {
            setTransientCredentials(password: password, passphrase: passphrase, for: profile.id)
            return
        }

        do {
            let account = keychain.keychainAccount(for: profile.id, kind: "profile")
            switch profile.authType {
            case .password:
                try keychain.deletePassphrase(account: account)
                if let password {
                    if password.isEmpty {
                        try keychain.deletePassword(account: account)
                    } else {
                        try keychain.savePassword(password, account: account)
                    }
                }
            case .privateKey:
                try keychain.deletePassword(account: account)
                if let passphrase {
                    if passphrase.isEmpty {
                        try keychain.deletePassphrase(account: account)
                    } else {
                        try keychain.savePassphrase(passphrase, account: account)
                    }
                }
            }
            clearTransientCredentials(for: profile.id)
        } catch {
            // The form closes after saving. Keep the entered values usable for
            // this session instead of falling back to stale Keychain secrets.
            // Nil means unchanged; retain any existing session credentials then.
            if password != nil || passphrase != nil {
                setTransientCredentials(password: password, passphrase: passphrase, for: profile.id)
            }
            errorMessage = String(
                format: String(localized: "The connection profile was saved, but Keychain credentials could not be updated. Any entered credentials are available only for this session. %@"),
                error.localizedDescription
            )
        }
    }

    /// Asks the user to confirm before deleting a profile (and its Keychain
    /// credentials). The actual `delete(profile:)` runs only after approval.
    func requestDelete(profile: ConnectionProfile) {
        guard canDeleteProfile(profile) else { return }
        confirmDeleteProfile = profile
    }

    func delete(profile: ConnectionProfile) {
        defer { confirmDeleteProfile = nil }
        // The connection (or pre-connect confirmation) may have started while
        // the confirmation dialog was open.
        guard canDeleteProfile(profile) else { return }
        do {
            profiles = try store.delete(id: profile.id)
            deletedProfileIDs.insert(profile.id)
            clearTransientCredentials(for: profile.id)
            clearPendingPrompts(forDeletedProfileID: profile.id)
            let account = keychain.keychainAccount(for: profile.id, kind: "profile")
            do {

                try keychain.deletePassword(account: account)

            } catch {

                AppLogging.keychain.error("failed to delete keychain password: \(error.localizedDescription, privacy: .public)")

            }

            do {

                try keychain.deletePassphrase(account: account)

            } catch {

                AppLogging.keychain.error("failed to delete keychain passphrase: \(error.localizedDescription, privacy: .public)")

            }
            if selectedProfileID == profile.id {
                selectedProfileID = profiles.first?.id
            }
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func clearPendingPrompts(forDeletedProfileID profileID: UUID) {
        // Defensive cleanup in case pending connect/prompt state was populated
        // for a profile that was removed.
        if pendingConnectProfile?.id == profileID {
            clearPendingConnectState()
        }
        if pendingCredentialPrompt?.profile.id == profileID {
            pendingCredentialPrompt = nil
        }
        let resolvesEndpointWarning = pendingEndpointChange?.profileID == profileID
            || endpointWarningAfterError?.profileID == profileID
        pendingEndpointChanges.removeAll { $0.profileID == profileID }
        if endpointWarningAfterError?.profileID == profileID {
            endpointWarningAfterError = nil
        }
        if resolvesEndpointWarning {
            pendingEndpointChange = nil
            finishEndpointWarningResolution()
        }
        pendingInitialTrustProfiles.removeAll { $0.id == profileID }
        if showInitialTrustConfirmation, pendingInitialTrustProfiles.isEmpty {
            showInitialTrustConfirmation = false
        }
        pendingNewProfileTrustProfiles.removeAll { $0.id == profileID }
        if showNewProfileTrustConfirmation, pendingNewProfileTrustProfiles.isEmpty {
            showNewProfileTrustConfirmation = false
        }
    }

    func requestConnect(profile: ConnectionProfile) {
        guard !deletedProfileIDs.contains(profile.id) else { return }
        connectRequestGeneration &+= 1
        pendingConnectProfile = nil
        showRootWarning = false
        showRsaKeyWarning = false
        rootWarningAcknowledged = false
        rsaWarningAcknowledged = false
        do {
            if let change = try store.endpointChange(for: profile) {
                pendingConnectProfile = profile
                pendingEndpointChange = change
                showEndpointChangeWarning = true
                return
            }
        } catch {
            errorMessage = error.localizedDescription
            return
        }

        pendingConnectProfile = profile
        resumePendingConnect()
    }

    private func resumePendingConnect() {
        let generation = connectRequestGeneration
        Task { await continueConnectAfterWarnings(generation: generation) }
    }

    private func continueConnectAfterWarnings(generation: Int) async {
        guard generation == connectRequestGeneration else { return }
        guard let profile = pendingConnectProfile,
              !deletedProfileIDs.contains(profile.id) else {
            clearPendingConnectState()
            return
        }

        if profile.isRootUser, !rootWarningAcknowledged {
            showRootWarning = true
            return
        }

        if profile.authType == .privateKey, !rsaWarningAcknowledged {
            // The private-key pre-check decrypts the key (bcrypt KDF) and reads
            // the Keychain; run it off the main actor so Connect does not
            // freeze the UI (beachball) while inspecting an encrypted key.
            let inspector = rsaKeyInspector
            let keychain = keychain
            let bookmarkService = bookmarkService
            let sessionCredentials = transientCredentials[profile.id]
            let hasTransientCredentials = sessionCredentials != nil
            let transientPassphrase = sessionCredentials?.passphrase?.text
            let usesRsa = await BlockingWork.run(priority: .userInitiated) {
                if hasTransientCredentials {
                    return Self.inspectRsa(profile: profile, bookmarkService: bookmarkService, passphrase: transientPassphrase)
                }
                return inspector(profile, keychain, bookmarkService)
            }
            onRsaInspectionCompleted?(usesRsa)
            guard generation == connectRequestGeneration,
                  pendingConnectProfile?.id == profile.id,
                  !deletedProfileIDs.contains(profile.id) else { return }
            switch usesRsa {
            case .some(true):
                showRsaKeyWarning = true
                return
            case .some(false):
                break
            case .none:
                // Cannot determine the algorithm (e.g. an encrypted key with no
                // saved passphrase). Skip the RSA warning and proceed to
                // connect; authentication failure surfaces the passphrase
                // prompt instead of blocking the flow here.
                break
            }
        }

        guard generation == connectRequestGeneration,
              let profileToConnect = pendingConnectProfile,
              profileToConnect.id == profile.id,
              !deletedProfileIDs.contains(profileToConnect.id) else { return }
        beginInFlightConnect(for: profileToConnect.id)
        clearPendingConnectState()
        Task {
            defer { endInFlightConnect(for: profileToConnect.id) }
            await connect(profile: profileToConnect)
        }
    }

    func cancelPendingConnect() {
        clearPendingConnectState()
    }

    private func clearPendingConnectState() {
        connectRequestGeneration &+= 1
        pendingConnectProfile = nil
        showRootWarning = false
        showRsaKeyWarning = false
        rootWarningAcknowledged = false
        rsaWarningAcknowledged = false
    }

    func acceptEndpointChange() {
        guard let change = pendingEndpointChange else { return }

        do {
            try store.acceptEndpointChange(change)
            pendingEndpointChanges.removeAll { $0.id == change.id }
            pendingEndpointChange = nil

            finishEndpointWarningResolution()
        } catch {
            // INVARIANT: Failed unrelated warning resolution leaves pending connect queued (#1575).
            retainEndpointChangeForRetry(change)
            pendingEndpointChange = nil
            showEndpointChangeWarning = false
            if pendingConnectProfile?.id == change.profileID {
                clearPendingConnectState()
            }
            errorMessage = error.localizedDescription
            endpointWarningAfterError = change
        }
    }

    func restoreTrustedEndpoint() {
        guard let change = pendingEndpointChange else { return }

        do {
            profiles = try store.restoreTrustedEndpoint(for: change)
            pendingEndpointChanges.removeAll { $0.id == change.id }
            pendingEndpointChange = nil
            let cancelsPendingConnect = pendingConnectProfile?.id == change.profileID
            if cancelsPendingConnect {
                clearPendingConnectState()
            }

            finishEndpointWarningResolution()
        } catch {
            retainEndpointChangeForRetry(change)
            pendingEndpointChange = nil
            showEndpointChangeWarning = false
            if pendingConnectProfile?.id == change.profileID {
                clearPendingConnectState()
            }
            errorMessage = error.localizedDescription
            endpointWarningAfterError = change
        }
    }

    func confirmInitialTrust() {
        do {
            try store.seedInitialTrust(for: pendingInitialTrustProfiles)
            pendingInitialTrustProfiles = []
            showInitialTrustConfirmation = false
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func declineInitialTrust() {
        pendingInitialTrustProfiles = []
        showInitialTrustConfirmation = false
    }

    func confirmNewProfileTrust() {
        do {
            try store.trustProfiles(pendingNewProfileTrustProfiles)
            pendingNewProfileTrustProfiles = []
            showNewProfileTrustConfirmation = false
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func declineNewProfileTrust() {
        pendingNewProfileTrustProfiles = []
        showNewProfileTrustConfirmation = false
    }

    private func finishEndpointWarningResolution() {
        if pendingEndpointChanges.isEmpty {
            showEndpointChangeWarning = false
            restartPendingConnectAfterEndpointWarnings()
        } else {
            presentNextEndpointChangeWarning()
        }
    }

    private func restartPendingConnectAfterEndpointWarnings() {
        guard let profile = pendingConnectProfile else { return }
        clearPendingConnectState()
        if !deletedProfileIDs.contains(profile.id) {
            requestConnect(profile: profile)
        }
    }

    private func presentNextEndpointChangeWarning() {
        guard let next = pendingEndpointChanges.first else { return }
        pendingEndpointChange = next
        showEndpointChangeWarning = true
    }

    private func retainEndpointChangeForRetry(_ change: ProfileEndpointChange) {
        if !pendingEndpointChanges.contains(where: { $0.profileID == change.profileID }) {
            pendingEndpointChanges.insert(change, at: 0)
        }
    }

    func dismissErrorMessage() {
        errorMessage = nil
        guard let change = endpointWarningAfterError else { return }
        endpointWarningAfterError = nil
        guard !deletedProfileIDs.contains(change.profileID),
              pendingEndpointChanges.contains(where: { $0.profileID == change.profileID }) else { return }
        presentNextEndpointChangeWarning()
    }

    func confirmRootConnect() {
        showRootWarning = false
        rootWarningAcknowledged = true
        resumePendingConnect()
    }

    func confirmRsaConnect() {
        showRsaKeyWarning = false
        rsaWarningAcknowledged = true
        resumePendingConnect()
    }

    // MARK: - Interactive credential prompt (Issue #213)

    enum CredentialPromptKind {
        case password
        case passphrase
    }

    @Published var pendingCredentialPrompt: (profile: ConnectionProfile, kind: CredentialPromptKind)?

    func beginPasswordPrompt(for profile: ConnectionProfile) {
        guard !deletedProfileIDs.contains(profile.id) else { return }
        pendingCredentialPrompt = (profile, .password)
    }

    func beginPassphrasePrompt(for profile: ConnectionProfile) {
        guard !deletedProfileIDs.contains(profile.id) else { return }
        pendingCredentialPrompt = (profile, .passphrase)
    }

    func confirmCredentialPrompt(credential: SensitiveString, saveToKeychain: Bool) {
        var connectionScheduled = false
        defer {
            // Rejected submissions remain owned here; accepted buffers are
            // cleared by the connection attempt, including its early exits.
            if !connectionScheduled { credential.clear() }
        }
        guard let prompt = pendingCredentialPrompt else { return }
        if deletedProfileIDs.contains(prompt.profile.id) {
            pendingCredentialPrompt = nil
            return
        }

        // Only the empty check trims: SSH passwords/passphrases may legitimately
        // contain leading/trailing whitespace, which must be preserved both in
        // the Keychain and in the override used for the connection.
        guard !credential.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }

        let account = keychain.keychainAccount(for: prompt.profile.id, kind: "profile")
        let profile = prompt.profile
        let kind = prompt.kind

        if saveToKeychain {
            do {
                switch kind {
                case .password:
                    try keychain.savePassword(credential.text, account: account)
                case .passphrase:
                    try keychain.savePassphrase(credential.text, account: account)
                }
            } catch {
                errorMessage = error.localizedDescription
                return
            }
            // The Keychain now holds the value the user just confirmed. Drop
            // any session-only credentials so later connections in this
            // session read the saved value instead of a stale transient one
            // (issue #1154).
            clearTransientCredentials(for: prompt.profile.id)
        }

        beginInFlightConnect(for: profile.id)
        pendingCredentialPrompt = nil
        connectionScheduled = true
        Task {
            defer { endInFlightConnect(for: profile.id) }
            await connect(
                profile: profile,
                allowCredentialPrompt: false,
                promptCredential: (kind, credential)
            )
        }
    }

    func cancelCredentialPrompt() {
        pendingCredentialPrompt = nil
    }

    // MARK: - Connect

    func connect(profile: ConnectionProfile, allowCredentialPrompt: Bool = true) async {
        await connect(profile: profile, allowCredentialPrompt: allowCredentialPrompt, promptCredential: nil)
    }

    private func connect(
        profile: ConnectionProfile,
        allowCredentialPrompt: Bool,
        promptCredential: (kind: CredentialPromptKind, value: SensitiveString)?
    ) async {
        // Keep prompt credentials local to this attempt, never in a retry cache
        // shared with another profile (issue #778).
        let consumedTransientCredentials = transientCredentials[profile.id]
        defer {
            promptCredential?.value.clear()
            if let consumedTransientCredentials {
                clearTransientCredentials(for: profile.id, matching: consumedTransientCredentials)
            }
        }
        guard !deletedProfileIDs.contains(profile.id) else { return }
        beginInFlightConnect(for: profile.id)
        defer { endInFlightConnect(for: profile.id) }
        do {
            if profile.authType == .privateKey {
                guard let bookmark = profile.privateKeyBookmark else {
                    errorMessage = String(localized: "Access to the private key was denied. Open the connection settings and use Browse… to select the key again.")
                    return
                }

                try await bookmarkService.withAccess(to: bookmark) { keyURL in
                    var connectProfile = profile
                    connectProfile.privateKeyPath = keyURL.path
                    try await performConnect(
                        profile: profile,
                        connectProfile: connectProfile,
                        allowCredentialPrompt: allowCredentialPrompt,
                        promptCredential: promptCredential,
                        transientCredentials: consumedTransientCredentials
                    )
                }
            } else {
                try await performConnect(
                    profile: profile,
                    connectProfile: profile,
                    allowCredentialPrompt: allowCredentialPrompt,
                    promptCredential: promptCredential,
                    transientCredentials: consumedTransientCredentials
                )
            }
        } catch {
            if pendingCredentialPrompt == nil {
                errorMessage = error.dockBridgeUserMessage
            }
        }
    }

    private static func credentialValues(
        from credentials: TransientCredentialPair,
        authType: AuthType
    ) -> (password: String?, passphrase: String?) {
        (authType == .password ? credentials.password?.text : nil,
         authType == .privateKey ? credentials.passphrase?.text : nil)
    }

    /// Returns credential snapshots for one connection attempt. Callers must
    /// not retain the returned strings; Swift string copies cannot be zeroized.
    func credentialsForConnection(profile: ConnectionProfile) throws -> (password: String?, passphrase: String?) {
        if let credentials = transientCredentials[profile.id] {
            return Self.credentialValues(from: credentials, authType: profile.authType)
        }
        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        return (profile.authType == .password ? try keychain.loadPassword(account: account) : nil,
                profile.authType == .privateKey ? try keychain.loadPassphrase(account: account) : nil)
    }

    private func storedCredentialsForConnection(
        profile: ConnectionProfile,
        transientCredentials: TransientCredentialPair?
    ) async throws -> (password: String?, passphrase: String?) {
        if let transientCredentials {
            return Self.credentialValues(from: transientCredentials, authType: profile.authType)
        }
        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        let keychain = keychain
        let authType = profile.authType
        return try await BlockingWork.run(priority: .userInitiated) {
            (authType == .password ? try keychain.loadPassword(account: account) : nil,
             authType == .privateKey ? try keychain.loadPassphrase(account: account) : nil)
        }
    }

    private func performConnect(
        profile: ConnectionProfile,
        connectProfile: ConnectionProfile,
        allowCredentialPrompt: Bool,
        promptCredential: (kind: CredentialPromptKind, value: SensitiveString)?,
        transientCredentials: TransientCredentialPair?
    ) async throws {
        let credentials = try await storedCredentialsForConnection(
            profile: connectProfile,
            transientCredentials: transientCredentials
        )
        var password = credentials.password
        var passphrase = credentials.passphrase

        defer {
            SensitiveString.clear(&password)
            SensitiveString.clear(&passphrase)
        }

        // Materialize plain Strings only for the bridge call, not while the
        // prompt is queued. The one-time input overrides stale saved values.
        // Swift/UniFFI String copies cannot be guaranteed to be zeroized.
        if let promptCredential {
            switch promptCredential.kind {
            case .password:
                password = promptCredential.value.text
            case .passphrase:
                passphrase = promptCredential.value.text
            }
            promptCredential.value.clear()
        }

        if allowCredentialPrompt, connectProfile.authType == .password,
           password == nil || password?.isEmpty == true {
            beginPasswordPrompt(for: profile)
            return
        }

        guard !deletedProfileIDs.contains(profile.id) else { return }

        do {
            try await bridge.connect(profile: connectProfile, password: password, passphrase: passphrase)
        } catch {
            if allowCredentialPrompt, error.isAuthenticationFailure {
                if connectProfile.authType == .password {
                    beginPasswordPrompt(for: profile)
                } else if connectProfile.authType == .privateKey {
                    beginPassphrasePrompt(for: profile)
                }
            }
            throw error
        }

        // Only persist `lastConnectedAt` when the profile still exists in the
        // view model; never resurrect a deleted profile in `profiles.json` (#1452).
        if !deletedProfileIDs.contains(profile.id),
           var updated = profiles.first(where: { $0.id == profile.id }) {
            updated.lastConnectedAt = Date()
            profiles = try store.upsert(updated)
            selectedProfileID = updated.id
        }
    }

    /// Runs off the main actor; returns `.some(true)` when the private key is
    /// RSA, `.some(false)` otherwise, and `nil` when the key cannot be
    /// inspected (missing bookmark / undecryptable key).
    private nonisolated static func inspectRsa(
        profile: ConnectionProfile,
        keychain: any ProfileCredentialStoring,
        bookmarkService: SecurityScopedBookmarkService
    ) -> Bool? {
        guard profile.privateKeyBookmark != nil else { return nil }

        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        var passphrase: String? = try? keychain.loadPassphrase(account: account)
        defer {
            SensitiveString.clear(&passphrase)
        }

        return inspectRsa(profile: profile, bookmarkService: bookmarkService, passphrase: passphrase)
    }

    private nonisolated static func inspectRsa(
        profile: ConnectionProfile,
        bookmarkService: SecurityScopedBookmarkService,
        passphrase: String?
    ) -> Bool? {
        guard let bookmark = profile.privateKeyBookmark else { return nil }
        do {
            return try bookmarkService.withAccess(to: bookmark) { keyURL in
                let algorithm = try inspectPrivateKeyAlgorithm(keyPath: keyURL.path, passphrase: passphrase)
                return algorithm == .rsa
            }
        } catch {
            // Pre-check only: an undecryptable key (e.g. encrypted key with no
            // saved passphrase) returns "unknown" so the connection proceeds to
            // the passphrase prompt. No user-facing error is raised here.
            return nil
        }
    }

    func disconnect() async {
        let profileID = connectedProfileID
        defer {
            if let profileID {
                clearTransientCredentials(for: profileID)
            }
        }
        do {
            try await bridge.disconnect()
        } catch {
            errorMessage = error.localizedDescription
        }
    }

/// One-click reconnect to the selected (or last-connected) profile
    /// (Issue #223). Safe to call while connected: it disconnects first.
    func reconnect() {
        guard let profile = profiles.first(where: { $0.id == selectedProfileID })
            ?? profiles.first(where: { $0.id == connectedProfileID })
            ?? profiles.first
        else { return }
        Task {
            if connectionStatus.isConnected || connectionStatus.isConnecting {
                await disconnect()
            }
            // Reconnect must pass through the same endpoint-change, root-user,
            // and RSA-key confirmation gates as a normal Connect.
            requestConnect(profile: profile)
        }
    }

    func saveSessionPaths(for profileID: UUID, localPath: String?, remotePath: String?) {
        guard var profile = profiles.first(where: { $0.id == profileID }) else { return }
        if let localPath {
            profile.lastLocalPath = localPath
        }
        if let remotePath {
            profile.lastRemotePath = remotePath
        }
        do {
            profiles = try store.upsert(profile)
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    /// Handles an sftp:// URL open by asking for confirmation before any
    /// profile is saved or any connection starts (issue #1576).
    func handleSFTPURL(_ url: URL) {
        guard url.scheme?.lowercased() == "sftp", let host = url.host,
              pendingExternalSFTPRequest == nil else { return }
        // URL.user and URL.path are already percent-decoded. Decoding again
        // would turn a literal "%20" in a name (encoded as %2520 in the URL)
        // into a space (issue #1153).
        let username = url.user ?? ""
        // A profile cannot be connected without a username (the form also
        // requires one), so keep the unsaved prefill out of the store.
        guard !username.isEmpty else { return }
        guard !Self.hasUnsafeControlCharacters(in: host),
              !Self.hasUnsafeControlCharacters(in: username) else {
            errorMessage = String(localized: "Invalid endpoint in sftp URL.")
            return
        }
        // URL.port is only populated for well-formed values; reject anything
        // outside the valid UInt16 range instead of crashing on conversion.
        let port: UInt16
        if let raw = url.port {
            guard let converted = UInt16(exactly: raw), converted > 0 else {
                errorMessage = String(localized: "Invalid port in sftp URL.")
                return
            }
            port = converted
        } else {
            port = 22
        }

        guard !Self.hasUnsafeControlCharacters(in: url.path) else {
            errorMessage = String(localized: "Invalid remote path in sftp URL.")
            return
        }
        let remotePath: String?
        do {
            remotePath = try Self.normalizedSFTPRemotePath(url.path)
        } catch {
            errorMessage = String(localized: "Invalid remote path in sftp URL.")
            return
        }

        let target = resolvedExternalSFTPTarget(
            host: host,
            port: port,
            username: username,
            remotePath: remotePath
        )
        pendingExternalSFTPRequest = ExternalSFTPRequest(
            profile: target.profile,
            isNewProfile: target.isNewProfile
        )
    }

    /// Applies a confirmed external URL request. Unconfirmed requests never
    /// reach the store or the connection pipeline.
    func confirmExternalSFTPRequest(_ request: ExternalSFTPRequest, connect: Bool) {
        guard request == pendingExternalSFTPRequest else { return }
        pendingExternalSFTPRequest = nil

        let resolvedTarget = resolvedExternalSFTPTarget(
            host: request.profile.host,
            port: request.profile.port,
            username: request.profile.username,
            remotePath: request.profile.initialRemotePath
        )
        guard resolvedTarget.isNewProfile == request.isNewProfile else {
            errorMessage = String(localized: "The connection profile changed before the sftp link was confirmed. Open the link again.")
            return
        }

        if request.isNewProfile {
            applyConfirmedExternalSFTPProfile(request.profile, persist: true, connect: connect)
            return
        }

        guard resolvedTarget.profile.id == request.profile.id else {
            errorMessage = String(localized: "The connection profile changed before the sftp link was confirmed. Open the link again.")
            return
        }
        applyConfirmedExternalSFTPProfile(
            resolvedTarget.profile,
            persist: request.profile.initialRemotePath != nil,
            connect: connect
        )
    }

    private func applyConfirmedExternalSFTPProfile(
        _ profile: ConnectionProfile,
        persist: Bool,
        connect: Bool
    ) {
        var profileToConnect = profile
        if persist {
            do {
                let updatedProfiles = try store.upsert(profile)
                profiles = updatedProfiles
                profileToConnect = updatedProfiles.first { $0.id == profile.id } ?? profile
            } catch {
                errorMessage = error.localizedDescription
                return
            }
        }
        selectedProfileID = profileToConnect.id
        if connect {
            requestConnect(profile: profileToConnect)
        }
    }

    func cancelExternalSFTPRequest() {
        pendingExternalSFTPRequest = nil
    }

    private func resolvedExternalSFTPTarget(
        host: String,
        port: UInt16,
        username: String,
        remotePath: String?
    ) -> (profile: ConnectionProfile, isNewProfile: Bool) {
        if let existing = profiles.first(where: {
            Self.profile($0, matchesHost: host, port: port, username: username)
        }) {
            var updated = existing
            if let remotePath {
                updated.initialRemotePath = remotePath
            }
            return (updated, false)
        }

        var profile = ConnectionProfile(name: "", host: host, port: port, username: username)
        profile.initialRemotePath = remotePath
        return (profile, true)
    }

    private static func profile(
        _ profile: ConnectionProfile,
        matchesHost host: String,
        port: UInt16,
        username: String
    ) -> Bool {
        profile.host.caseInsensitiveCompare(host) == .orderedSame
            && profile.port == port
            && profile.username == username
    }

    private static func hasUnsafeControlCharacters(in value: String) -> Bool {
        value.unicodeScalars.contains { scalar in
            scalar.properties.generalCategory == .control
                || scalar.properties.generalCategory == .format
                || scalar.properties.generalCategory == .lineSeparator
                || scalar.properties.generalCategory == .paragraphSeparator
        }
    }

    private static func normalizedSFTPRemotePath(_ path: String) throws -> String? {
        guard !path.isEmpty, path != "/" else { return nil }
        let absolutePath = path.hasPrefix("/") ? path : "/" + path
        let normalized = try RemotePath.normalize(absolutePath)
        return normalized == "/" ? nil : normalized
    }

}
