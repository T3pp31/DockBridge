import SwiftUI

struct ConnectionListView: View {
    @ObservedObject var viewModel: ConnectionListViewModel
    @Binding var showNewConnection: Bool
    @Binding var editingProfile: ConnectionProfile?

    private var content: some View {
        Group {
            if viewModel.profiles.isEmpty {
                emptyState
            } else {
                profileList
            }
        }
        .alert(String(localized: "SSH Config Import"), isPresented: Binding(
            get: { viewModel.importResultMessage != nil },
            set: { if !$0 { viewModel.importResultMessage = nil } }
        )) {
            Button(String(localized: "OK"), role: .cancel) {}
        } message: {
            Text(viewModel.importResultMessage ?? "")
        }
    }

    @ToolbarContentBuilder
    private var toolbarContent: some ToolbarContent {
        ToolbarItemGroup {
            Menu {
                Button(String(localized: "New Connection…")) {
                    showNewConnection = true
                }
                Button(String(localized: "Import from SSH Config…")) {
                    Task { await viewModel.importFromSSHConfig() }
                }
            } label: {
                Label(String(localized: "Add"), systemImage: "plus")
            }

            if let selected = viewModel.profiles.first(where: { $0.id == viewModel.selectedProfileID }) {
                Button(String(localized: "Connect")) {
                    viewModel.requestConnect(profile: selected)
                }
                .buttonStyle(.borderedProminent)
                .disabled(viewModel.connectionStatus.isConnected || viewModel.connectionStatus.isConnecting)

                Button(String(localized: "Disconnect")) {
                    Task { await viewModel.disconnect() }
                }
                .disabled(!viewModel.canDisconnect)

                Button(String(localized: "Reconnect")) {
                    viewModel.reconnect()
                }
                .disabled(viewModel.connectionStatus.isConnecting)
            }
        }
    }

    var body: some View {
        content
            .navigationTitle(String(localized: "Connections"))
            .toolbar {
                toolbarContent
            }
            .alert(
                String(localized: "Connection endpoint changed"),
                isPresented: $viewModel.showEndpointChangeWarning,
                presenting: viewModel.pendingEndpointChange
            ) { _ in
                Button(String(localized: "Restore Previous"), role: .cancel) {
                    viewModel.restoreTrustedEndpoint()
                }
                Button(String(localized: "Keep New Endpoint"), role: .destructive) {
                    viewModel.acceptEndpointChange()
                }
            } message: { change in
                let format = String(localized: "The profile \"%@\" now points to %@. It previously used %@. If you did not make this change, restore the previous endpoint.")
                Text(String(
                    format: format,
                    change.profileName,
                    change.currentEndpointLabel,
                    change.trustedEndpointLabel
                ))
            }
            .alert(String(localized: "Connect as root?"), isPresented: $viewModel.showRootWarning) {
            Button(String(localized: "Cancel"), role: .cancel) {
                viewModel.cancelPendingConnect()
            }
            Button(String(localized: "Connect Anyway"), role: .destructive) {
                viewModel.confirmRootConnect()
            }
        } message: {
            Text(String(localized: "Connecting as root is discouraged. Continue only if you understand the risks."))
        }
        .alert(String(localized: "RSA private key warning"), isPresented: $viewModel.showRsaKeyWarning) {
            Button(String(localized: "Cancel"), role: .cancel) {
                viewModel.cancelPendingConnect()
            }
            Button(String(localized: "Connect Anyway"), role: .destructive) {
                viewModel.confirmRsaConnect()
            }
        } message: {
            Text(String(localized: "This connection uses an RSA private key. RSA key authentication may be vulnerable to timing attacks (Marvin Attack). Prefer Ed25519 or ECDSA keys when possible."))
        }
        .alert(String(localized: "Trust connection endpoints?"), isPresented: $viewModel.showInitialTrustConfirmation) {
            Button(String(localized: "Not Now"), role: .cancel) {
                viewModel.declineInitialTrust()
            }
            Button(String(localized: "Trust Endpoints")) {
                viewModel.confirmInitialTrust()
            }
        } message: {
            Text(String(localized: "DockBridge will remember the host, port, and username for your saved connections to detect unauthorized changes. Confirm only if these profiles belong to you."))
        }
        .alert(String(localized: "Trust new connection endpoints?"), isPresented: $viewModel.showNewProfileTrustConfirmation) {
            Button(String(localized: "Not Now"), role: .cancel) {
                viewModel.declineNewProfileTrust()
            }
            Button(String(localized: "Trust Endpoints")) {
                viewModel.confirmNewProfileTrust()
            }
        } message: {
            Text(String(localized: "DockBridge found new saved connections without trusted endpoints. Trust only profiles you added yourself."))
        }
        .alert(
            String(localized: "Open SFTP Link?"),
            isPresented: Binding(
                get: { viewModel.pendingExternalSFTPRequest != nil },
                set: { if !$0 { viewModel.cancelExternalSFTPRequest() } }
            ),
            presenting: viewModel.pendingExternalSFTPRequest
        ) { request in
            if request.isNewProfile {
                Button(String(localized: "Save Profile")) {
                    viewModel.confirmExternalSFTPRequest(request, connect: false)
                }
                Button(String(localized: "Save and Connect")) {
                    viewModel.confirmExternalSFTPRequest(request, connect: true)
                }
            } else {
                Button(String(localized: "Connect")) {
                    viewModel.confirmExternalSFTPRequest(request, connect: true)
                }
            }
            Button(String(localized: "Cancel"), role: .cancel) {
                viewModel.cancelExternalSFTPRequest()
            }
        } message: { request in
            Text(externalSFTPMessage(for: request))
        }
        .errorAlert(message: $viewModel.errorMessage, onDismiss: viewModel.dismissErrorMessage)
        .sheet(item: Binding(
            get: {
                viewModel.pendingCredentialPrompt.map { prompt in
                    CredentialPromptItem(profile: prompt.profile, kind: prompt.kind)
                }
            },
            set: { newValue in
                if newValue == nil {
                    viewModel.cancelCredentialPrompt()
                }
            }
        )) { item in
            CredentialPromptSheet(
                profileName: item.profile.displayName,
                kind: item.kind,
                onConfirm: { credential, save in
                    viewModel.confirmCredentialPrompt(credential: credential, saveToKeychain: save)
                },
                onCancel: viewModel.cancelCredentialPrompt
            )
        }
        .confirmationDialog(
            String(localized: "Delete Profile?"),
            isPresented: Binding(
                get: { viewModel.confirmDeleteProfile != nil },
                set: { if !$0 { viewModel.confirmDeleteProfile = nil } }
            ),
            titleVisibility: .visible,
            presenting: viewModel.confirmDeleteProfile
        ) { profile in
            Button(String(localized: "Delete"), role: .destructive) {
                viewModel.delete(profile: profile)
            }
            Button(String(localized: "Cancel"), role: .cancel) {
                viewModel.confirmDeleteProfile = nil
            }
        } message: { profile in
            let format = String(localized: "Delete \"%@\"? The saved password/passphrase for this profile will also be removed from the Keychain.")
            Text(String(format: format, profile.name))
        }
    }

    private struct CredentialPromptItem: Identifiable {
        let profile: ConnectionProfile
        let kind: ConnectionListViewModel.CredentialPromptKind

        var id: String {
            switch kind {
            case .password: return "\(profile.id.uuidString)-password"
            case .passphrase: return "\(profile.id.uuidString)-passphrase"
            }
        }
    }

    @ViewBuilder
    private var profileList: some View {
        List(selection: $viewModel.selectedProfileID) {
            profileRows
        }
        .contextMenu(forSelectionType: UUID.self) { ids in
            profileContextMenu(for: ids)
        } primaryAction: { ids in
            guard let profile = singleSelectedProfile(from: ids) else { return }
            guard !viewModel.connectionStatus.isConnected,
                  !viewModel.connectionStatus.isConnecting
            else { return }
            viewModel.requestConnect(profile: profile)
        }
        .searchable(text: $viewModel.searchText, prompt: String(localized: "Search connections"))
        .accessibilityIdentifier(AccessibilityID.connectionList)
    }

    private var emptyState: some View {
        ContentUnavailableView {
            Label(String(localized: "No connections"), systemImage: "server.rack")
        } description: {
            Text(String(localized: "Add a connection profile to connect to a remote host."))
        } actions: {
            Button(String(localized: "Add Connection")) {
                showNewConnection = true
            }
            .accessibilityIdentifier(AccessibilityID.connectionAddButton)
            .buttonStyle(.borderedProminent)
            .buttonBorderShape(.capsule)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var profileRows: some View {
        ForEach(viewModel.filteredProfiles) { profile in
            HStack(spacing: 8) {
                connectionIndicator(for: profile)

                VStack(alignment: .leading, spacing: 4) {
                    Text(profile.displayName)
                        .font(.headline)
                    Text(profile.endpointLabel)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 6)
            .background(
                isRowActive(profile) ? Color.primary.opacity(0.06) : Color.clear
            )
            .tag(profile.id)
        }
    }

    @ViewBuilder
    private func profileContextMenu(for ids: Set<UUID>) -> some View {
        if let profile = singleSelectedProfile(from: ids) {
            if viewModel.isActiveProfile(profile) {
                Button(String(localized: "Disconnect")) {
                    Task { await viewModel.disconnect() }
                }
                .disabled(!viewModel.canDisconnect)
            } else {
                Button(String(localized: "Connect")) {
                    viewModel.requestConnect(profile: profile)
                }
                .disabled(
                    viewModel.connectionStatus.isConnected
                        || viewModel.connectionStatus.isConnecting
                )
            }

            Button(String(localized: "Edit")) {
                editingProfile = profile
            }

            Button(String(localized: "Delete"), role: .destructive) {
                viewModel.requestDelete(profile: profile)
            }
            .disabled(!viewModel.canDeleteProfile(profile))
        }
    }

    @ViewBuilder
    private func connectionIndicator(for profile: ConnectionProfile) -> some View {
        let isActiveProfile = viewModel.connectedProfileID == profile.id
        let status = viewModel.connectionStatus

        Group {
            if isActiveProfile && (status.isConnected || status.isConnecting) {
                ConnectionStatusIndicator(status: status)
            } else {
                // Reserved indicator slot keeps row alignment stable while a
                // profile is not connected (Issue #226, preserving #146's
                // non-color shape cue).
                Image(systemName: "circle")
                    .foregroundStyle(.clear)
                    .accessibilityHidden(true)
            }
        }
        .frame(width: 18, height: 18)
    }

    private func externalSFTPMessage(for request: ConnectionListViewModel.ExternalSFTPRequest) -> String {
        var lines = [String(
            format: String(localized: "Endpoint: %@"),
            request.profile.endpointLabel
        )]
        if let remotePath = request.profile.initialRemotePath {
            lines.append(String(
                format: String(localized: "Remote path: %@"),
                remotePath
            ))
        }
        lines.append(request.isNewProfile
            ? String(localized: "Choose whether to save this endpoint as a new connection profile.")
            : String(localized: "Connect only if you expected this link."))
        return lines.joined(separator: "\n")
    }

    private func singleSelectedProfile(from ids: Set<UUID>) -> ConnectionProfile? {
        guard ids.count == 1, let id = ids.first else { return nil }
        return viewModel.profiles.first { $0.id == id }
    }

    private func isRowActive(_ profile: ConnectionProfile) -> Bool {
        viewModel.connectedProfileID == profile.id
            && (viewModel.connectionStatus.isConnected || viewModel.connectionStatus.isConnecting)
    }
}
