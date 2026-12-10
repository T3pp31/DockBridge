import SwiftUI

struct MainView: View {
    @ObservedObject private var bridge: RustBridgeService
    @ObservedObject private var connectionList: ConnectionListViewModel
    @ObservedObject private var transferQueue: TransferQueueViewModel
    @ObservedObject private var viewModel: MainViewModel
    @ObservedObject private var updateCheck: UpdateCheckViewModel

    @Binding private var showSettings: Bool
    @SceneStorage("sidebarHidden") private var sidebarHidden = false
    @State private var showNewConnection = false
    @State private var editingProfile: ConnectionProfile?
    @SceneStorage("isTransferQueueExpanded") private var isTransferQueueExpanded = true

    private var columnVisibility: NavigationSplitViewVisibility {
        sidebarHidden ? .detailOnly : .all
    }
    @State private var settingsConfig = AppConfig.default

    init(
        bridge: RustBridgeService,
        connectionList: ConnectionListViewModel,
        transferQueue: TransferQueueViewModel,
        viewModel: MainViewModel,
        updateCheck: UpdateCheckViewModel,
        showSettings: Binding<Bool>
    ) {
        _bridge = ObservedObject(wrappedValue: bridge)
        _connectionList = ObservedObject(wrappedValue: connectionList)
        _transferQueue = ObservedObject(wrappedValue: transferQueue)
        _viewModel = ObservedObject(wrappedValue: viewModel)
        _updateCheck = ObservedObject(wrappedValue: updateCheck)
        _showSettings = showSettings
        _settingsConfig = State(initialValue: AppSettingsService.shared.loadConfig())
    }

    var body: some View {
        NavigationSplitView(
            columnVisibility: Binding(
                get: { columnVisibility },
                set: { sidebarHidden = $0 == .detailOnly }
            )
        ) {
            ConnectionListView(
                viewModel: connectionList,
                showNewConnection: $showNewConnection,
                editingProfile: $editingProfile
            )
            .frame(minWidth: WindowLayout.sidebarMinWidth)
        } detail: {
            VStack(spacing: 0) {
                ConnectionStatusBar(
                    status: bridge.connectionStatus,
                    transferSummary: transferQueue.activeTransferSummary,
                    remoteEditSessions: viewModel.remoteEditSessions,
                    onRetryRemoteEditSession: { id in
                        Task { await viewModel.retryRemoteEditSession(id: id) }
                    },
                    onStopRemoteEditSession: viewModel.stopRemoteEditSession,
                    onStopAllRemoteEditSessions: viewModel.stopAllRemoteEditSessions
                )

                Divider()

                HSplitView {
                    LocalPaneView(viewModel: viewModel)
                        .frame(
                            minWidth: WindowLayout.paneMinWidth,
                            maxWidth: .infinity,
                            minHeight: 0,
                            maxHeight: .infinity
                        )
                        .layoutPriority(1)
                    RemotePaneView(viewModel: viewModel)
                        .frame(
                            minWidth: WindowLayout.paneMinWidth,
                            maxWidth: .infinity,
                            minHeight: 0,
                            maxHeight: .infinity
                        )
                        .layoutPriority(1)
                }
                .layoutPriority(1)
                .frame(minWidth: 0, maxWidth: .infinity, minHeight: 0, maxHeight: .infinity)

                Divider()

                TransferQueueView(viewModel: transferQueue, isExpanded: $isTransferQueueExpanded)
                    .frame(
                        minHeight: isTransferQueueExpanded
                            ? WindowLayout.transferQueueMinHeight
                            : nil,
                        idealHeight: isTransferQueueExpanded
                            ? WindowLayout.transferQueueIdealHeight
                            : nil
                    )
                    .fixedSize(horizontal: false, vertical: !isTransferQueueExpanded)
                    .layoutPriority(0)
            }
            .frame(minWidth: 0, maxWidth: .infinity, minHeight: 0, maxHeight: .infinity)
        }
        .navigationTitle(
            bridge.connectionStatus.endpointLabel
                ?? String(localized: "DockBridge — Not Connected")
        )
        .navigationSubtitle(viewModel.remotePath)
        .toolbar {
            ToolbarItemGroup {
                Button {
                    Task { await viewModel.uploadSelected() }
                } label: {
                    Label(String(localized: "Upload"), systemImage: "square.and.arrow.up")
                }
                .disabled(viewModel.selectedLocalItems.isEmpty || !viewModel.bridge.isConnected)

                Button {
                    Task { await viewModel.downloadSelected() }
                } label: {
                    Label(String(localized: "Download"), systemImage: "square.and.arrow.down")
                }
                .disabled(viewModel.selectedRemoteItems.isEmpty || !viewModel.bridge.isConnected)

                Button {
                    viewModel.showMkdirPrompt = true
                } label: {
                    Label(String(localized: "New Folder"), systemImage: "folder.badge.plus")
                }
                .disabled(!viewModel.bridge.isConnected)
            }

            ToolbarItem(placement: .automatic) {
                Button {
                    settingsConfig = AppSettingsService.shared.loadConfig()
                    showSettings = true
                } label: {
                    Label(String(localized: "Settings"), systemImage: "gearshape")
                }
                .accessibilityIdentifier(AccessibilityID.settingsButton)
            }
        }
        .sheet(isPresented: $showNewConnection) {
            ConnectionFormView { profile, password, passphrase, saveSecrets in
                connectionList.save(profile, password: password, passphrase: passphrase, saveSecrets: saveSecrets)
            }
        }
        .sheet(item: $editingProfile) { profile in
            ConnectionFormView(profile: profile) { updated, password, passphrase, saveSecrets in
                connectionList.save(updated, password: password, passphrase: passphrase, saveSecrets: saveSecrets)
            }
        }
        .sheet(isPresented: $showSettings) {
            // Reload the latest persisted config every time the sheet opens so
            // ⌘, or the toolbar gear never shows a stale copy (settings saved
            // through another path used to be rolled back).
            SettingsView(
                config: AppSettingsService.shared.loadConfig()
            ) { config in
                AppSettingsService.shared.saveConfig(config)
                showSettings = false
            }
        }
        .sheet(isPresented: $viewModel.showOverwriteAsk) {
            OverwriteAskSheet(
                destinationLabel: viewModel.overwriteAskDestination,
                onKeep: viewModel.cancelOverwriteAsk,
                onReplace: viewModel.confirmOverwriteAsk
            )
        }
        .onReceive(NotificationCenter.default.publisher(for: .appConfigDidChange)) { notification in
            guard let config = notification.object as? AppConfig else { return }
            viewModel.applyDefaultLocalConfig(config)
        }
        .sheet(isPresented: Binding(
            get: { bridge.pendingHostKeyChallenge != nil },
            set: { if !$0 { bridge.respondToHostKeyChallenge(accepted: false) } }
        )) {
            if let challenge = bridge.pendingHostKeyChallenge {
                HostKeyConfirmView(
                    challenge: challenge,
                    onAccept: { bridge.respondToHostKeyChallenge(accepted: true) },
                    onReject: { bridge.respondToHostKeyChallenge(accepted: false) }
                )
            }
        }
        .sheet(isPresented: Binding(
            get: { bridge.pendingKbdInteractiveChallenge != nil },
            set: { if !$0 { bridge.respondToKbdInteractiveChallenge(nil) } }
        )) {
            if let challenge = bridge.pendingKbdInteractiveChallenge {
                KeyboardInteractivePromptView(
                    challenge: challenge,
                    onSubmit: { answers in bridge.respondToKbdInteractiveChallenge(answers) },
                    onCancel: { bridge.respondToKbdInteractiveChallenge(nil) }
                )
                .id(challenge.id)
            }
        }
        .sheet(isPresented: $viewModel.showGoToPath) {
            GoToPathSheet(viewModel: viewModel)
        }
        .sheet(isPresented: $updateCheck.showUpdateSheet) {
            if let update = updateCheck.pendingUpdate {
                UpdateAvailableView(
                    update: update,
                    currentVersion: VersionComparator.currentAppVersion,
                    inAppUpdateInstallationEnabled: updateCheck.inAppUpdateInstallationEnabled,
                    isDownloading: updateCheck.isDownloadingUpdate,
                    downloadErrorMessage: updateCheck.downloadErrorMessage,
                    onDownload: {
                        Task {
                            await updateCheck.downloadUpdate()
                        }
                    },
                    onLater: updateCheck.skipUpdate,
                    onSkipVersion: updateCheck.skipVersion
                )
            }
        }
        .alert(
            updateCheck.manualCheckAlert?.title ?? "",
            isPresented: Binding(
                get: { updateCheck.manualCheckAlert != nil },
                set: { if !$0 { updateCheck.manualCheckAlert = nil } }
            ),
            presenting: updateCheck.manualCheckAlert
        ) { _ in
            Button(String(localized: "OK"), role: .cancel) {
                updateCheck.manualCheckAlert = nil
            }
        } message: { alert in
            Text(alert.message)
        }
        .task {
            #if DEBUG
                if UITestHarness.isUpdateCheckDisabled {
                    return
                }
            #endif
            await updateCheck.checkOnLaunch(
                isHostKeyBlocking: bridge.pendingHostKeyChallenge != nil
            )
        }
        .onChange(of: bridge.pendingHostKeyChallenge) { _, challenge in
            if challenge == nil {
                updateCheck.onHostKeyDismissed()
            }
        }
        .onAppear {
            viewModel.onAppear()
        }
        .onDisappear {
            viewModel.onDisappear()
        }
        .onChange(of: bridge.isConnected) { _, isConnected in
            Task { await viewModel.onConnectionChanged(isConnected: isConnected) }
        }
        .onChange(of: viewModel.shouldRevealTransferQueue) { _, shouldReveal in
            guard shouldReveal else { return }
            isTransferQueueExpanded = true
            viewModel.shouldRevealTransferQueue = false
            Task { await transferQueue.refresh() }
        }
        .alert(
            String(localized: "Error"),
            isPresented: Binding(
                get: { viewModel.errorMessage != nil },
                set: { if !$0 { viewModel.errorMessage = nil } }
            )
        ) {
            switch viewModel.errorRecoveryKind {
            case .editConnection:
                Button(String(localized: "Edit Connection")) {
                    guard let profile = viewModel.recoveryConnectionProfile else { return }
                    viewModel.errorMessage = nil
                    editingProfile = profile
                }
                .disabled(!viewModel.canPerformErrorRecoveryAction)
                Button(String(localized: "OK"), role: .cancel) {
                    viewModel.errorMessage = nil
                }
            case .reconnect:
                Button(String(localized: "Reconnect")) {
                    viewModel.reconnect()
                }
                .disabled(!viewModel.canPerformErrorRecoveryAction)
                Button(String(localized: "OK"), role: .cancel) {
                    viewModel.errorMessage = nil
                }
            case .showInQueue:
                Button(String(localized: "Show in Queue")) {
                    viewModel.revealTransferQueue()
                }
                Button(String(localized: "OK"), role: .cancel) {
                    viewModel.errorMessage = nil
                }
            case .none:
                Button(String(localized: "OK"), role: .cancel) {
                    viewModel.errorMessage = nil
                }
            }
        } message: {
            Text(viewModel.errorMessage ?? "")
        }
        .windowMinSize(
            width: WindowLayout.mainMinWidth,
            height: WindowLayout.mainMinHeight
        )
    }
}
