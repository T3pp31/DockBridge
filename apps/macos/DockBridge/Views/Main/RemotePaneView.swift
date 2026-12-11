import SwiftUI

struct RemotePaneView: View {
    @ObservedObject var viewModel: MainViewModel
    @State private var isDropTargeted = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        VStack(alignment: .leading, spacing: WindowLayout.paneSpacing) {
            RemotePanePathBar(viewModel: viewModel)

            HStack(spacing: 6) {
                Image(systemName: "magnifyingglass")
                    .foregroundStyle(.secondary)
                TextField(String(localized: "Filter files"), text: $viewModel.remoteFilter)
                    .textFieldStyle(.plain)
                    .accessibilityIdentifier(AccessibilityID.remotePaneFilterField)
                if !viewModel.remoteFilter.isEmpty {
                    Button {
                        viewModel.remoteFilter = ""
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(.secondary)
                }
            }
            .padding(.horizontal, 6)

            Divider()

            if viewModel.bridge.isConnected {
                ExpandingFrame { size in
                    Group {
                        if viewModel.remoteItems.allSatisfy(\.isParentDirectory), !viewModel.isLoadingRemote {
                            ContentUnavailableView(
                                String(localized: "Folder is Empty"),
                                systemImage: "folder",
                                description: Text(String(localized: "No items in this directory."))
                            )
                        } else {
                            RemoteFileTable(viewModel: viewModel)
                                .opacity(viewModel.isLoadingRemote ? 0.5 : 1)
                                .allowsHitTesting(!viewModel.isLoadingRemote)
                        }
                    }
                    .frame(width: size.width, height: size.height)
                        .contextMenu(forSelectionType: String.self) { ids in
                            let items = transferableRemoteItems(from: ids)
                            if !items.isEmpty {
                                if items.count == 1, let item = items.first {
                                    Button(String(localized: "Copy Path")) {
                                        ClipboardHelper.copy(item.path)
                                    }
                                    Button(String(localized: "Open")) {
                                        Task { await viewModel.openRemoteFile(item) }
                                    }
                                }

                                let downloadTitle = items.count == 1
                                    ? String(localized: "Download")
                                    : String(
                                        format: String(localized: "Download %lld Items"),
                                        Int64(items.count)
                                    )
                                Button(downloadTitle) {
                                    viewModel.selectedRemoteItemIDs = Set(items.map(\.id))
                                    Task { await viewModel.downloadSelected() }
                                }

                                if items.count == 1, let item = items.first {
                                    Button(String(localized: "Get Info")) {
                                        viewModel.showRemoteInfo(item)
                                    }
                                    Button(String(localized: "Rename")) {
                                        viewModel.beginRename(item: item)
                                    }
                                    Button(String(localized: "Delete"), role: .destructive) {
                                        viewModel.requestDeleteRemote(item: item)
                                    }
                                }
                            }
                        } primaryAction: { ids in
                            if let item = singleSelectedRemoteItem(from: ids) ?? viewModel.selectedRemoteTableItem {
                                viewModel.openRemoteTableItem(item)
                            }
                        }
                        .onKeyPress(.return) {
                            if let item = viewModel.selectedRemoteTableItem {
                                viewModel.openRemoteTableItem(item)
                                return .handled
                            }
                            return .ignored
                        }
                        .overlay {
                            if isDropTargeted {
                                DropTargetOverlay(
                                    title: String(localized: "Drop to upload"),
                                    systemImage: "arrow.up.doc"
                                )
                                .padding(4)
                                .transition(.opacity.combined(with: .scale(scale: 0.98)))
                            }
                        }
                        .animation(reduceMotion ? nil : .easeInOut(duration: 0.2), value: isDropTargeted)
                }
                .layoutPriority(0)
            } else {
                ContentUnavailableView {
                    Label(String(localized: "Not connected to a remote host"), systemImage: "network.slash")
                } description: {
                    Text(String(localized: "Select a connection profile and press Connect."))
                        .accessibilityIdentifier(AccessibilityID.remoteDisconnectedState)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .frame(minWidth: 0, maxWidth: .infinity, minHeight: 0, maxHeight: .infinity)
        .padding(WindowLayout.panePadding)
        .modifier(RemotePaneDropModifier(viewModel: viewModel, isTargeted: $isDropTargeted))
        .simultaneousGesture(TapGesture().onEnded {
            viewModel.noteFocusedGoToPathPane(.remote)
        })
        .onChange(of: viewModel.selectedRemoteItemIDs) { _, newValue in
            if !newValue.isEmpty {
                viewModel.noteFocusedGoToPathPane(.remote)
            }
        }
        .task(id: viewModel.remotePath) {
            await viewModel.reloadRemote()
        }
        .sheet(isPresented: $viewModel.showDeleteConfirmation) {
            if let path = viewModel.pendingDeleteRemotePath {
                RemoteDeleteConfirmSheet(
                    path: path,
                    onCancel: {
                        viewModel.pendingDeleteRemotePath = nil
                        viewModel.showDeleteConfirmation = false
                    },
                    onDelete: {
                        Task { await viewModel.confirmDeleteRemote() }
                    }
                )
            } else {
                // The target was cleared while the sheet was presented (e.g.
                // by a racing update); close the now-contentless sheet so the
                // pane stays operable (issue #785).
                Color.clear.onAppear {
                    viewModel.showDeleteConfirmation = false
                }
            }
        }
        .sheet(isPresented: Binding(
            get: { viewModel.renameTarget != nil },
            set: { if !$0 { viewModel.renameTarget = nil } }
        )) {
            RemoteRenameSheet(viewModel: viewModel)
        }
        .sheet(isPresented: $viewModel.showMkdirPrompt) {
            RemoteNewFolderSheet(viewModel: viewModel)
        }
        .sheet(item: $viewModel.remoteInfoItem) { item in
            let title = String(
                format: String(localized: "Info — %@"),
                item.name
            )
            GetInfoSheet(
                title: title,
                rows: [
                    (String(localized: "Path"), item.path),
                    (
                        String(localized: "Kind"),
                        item.isDirectory ? String(localized: "Folder") : String(localized: "File")
                    ),
                    (String(localized: "Size"), ByteCountFormatter.string(
                        fromByteCount: Int64(clamping: item.size),
                        countStyle: .file
                    )),
                    (String(localized: "Modified"), item.modifiedAtSecs.map { secs in
                        DateFormatter.localizedString(
                            from: Date(timeIntervalSince1970: TimeInterval(secs)),
                            dateStyle: .medium,
                            timeStyle: .medium
                        )
                    } ?? "—"),
                    (
                        String(localized: "Permissions"),
                        item.permissions.map(PermissionFormatter.string(from:)) ?? "—"
                    ),
                ]
            )
        }
    }

    private func singleSelectedRemoteItem(from ids: Set<String>) -> RemoteFileRecord? {
        guard ids.count == 1, let id = ids.first else { return nil }
        return viewModel.remoteTableItems.first { $0.id == id }
    }

    private func transferableRemoteItems(from ids: Set<String>) -> [RemoteFileRecord] {
        viewModel.remoteTableItems.filter { ids.contains($0.id) && !$0.isParentDirectory }
    }
}
