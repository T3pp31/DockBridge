import Foundation

extension RemoteFileRecord: Identifiable {
    public var id: String { path }

    var isParentDirectory: Bool { name == ".." }

    var modificationDate: Date? {
        guard let modifiedAtSecs else { return nil }
        return Date(timeIntervalSince1970: TimeInterval(modifiedAtSecs))
    }

    var modificationSortKey: Date { modificationDate ?? .distantPast }

    static func parentEntry(for path: String) -> RemoteFileRecord? {
        guard path != "/", let parent = try? RemotePath.parent(of: path) else { return nil }
        return RemoteFileRecord(
            name: "..",
            path: parent,
            isDirectory: true,
            isSymlink: false,
            size: 0,
            modifiedAtSecs: nil,
            permissions: nil,
            uid: nil,
            gid: nil,
            symlinkTarget: nil,
            symlinkTargetIsDir: nil
        )
    }
}

extension TransferTaskRecord: Identifiable {
    /// Matches the terminal statuses removed by the transfer manager's clear-completed operation.
    var isFinished: Bool {
        switch status {
        case .completed, .failed, .cancelled:
            return true
        case .pending, .inProgress:
            return false
        }
    }
}

extension DockBridgeError {
    var userFriendlyMessage: String {
        switch self {
        case .HostKeyMismatch:
            return String(localized: "The server's identity has changed. Disconnect and verify with your server administrator.")
        case .HostKeyRejected:
            return String(localized: "Connection aborted because the host key was not approved.")
        case .AuthFailed:
            return String(localized: "Check the username and password.")
        case .PrivateKeyLoadFailed:
            return String(localized: "Unable to load the private key. Check the key file path, permissions, and passphrase.")
        case .ConnectionLost(let message), .Other(let message), .Config(let message):
            return Self.friendlyMessage(for: message)
        case .Cancelled:
            return String(localized: "Cancelled")
        }
    }

    static func isConnectionLostMessage(_ message: String) -> Bool {
        let lowercased = message.lowercased()
        if lowercased.contains("session closed")
            || lowercased.contains("connection reset")
            || lowercased.contains("broken pipe")
            || lowercased.contains("connection refused")
            || lowercased.contains("sender dropped")
            || lowercased.contains("channel closed")
            || lowercased.contains("recv error") {
            return true
        }
        // Match disconnect phrases rather than a bare token so a path
        // segment like "eof.txt" does not tear down a live session (issue #689).
        return lowercased.contains("unexpected eof")
            || lowercased.contains("eof while reading")
            || lowercased.contains("connection closed: eof")
            || lowercased.contains("eof from server")
    }

    /// Detects SSH authentication / private-key unlock failures from raw bridge messages.
    /// Prefer matching the underlying Generic message before friendly mapping.
    static func isAuthenticationMessage(_ message: String) -> Bool {
        let lowercased = message.lowercased()

        // Method unavailable is not recoverable via an interactive credential prompt.
        if lowercased.contains("password authentication is not supported") {
            return false
        }

        // Known friendly mapping produced by `friendlyMessage(for:)`.
        if lowercased.contains("check the username and password") {
            return true
        }

        return lowercased.contains("authentication failed")
            || lowercased.contains("auth failed")
            || lowercased.contains("failed to load private key")
            || lowercased.contains("incorrect passphrase")
    }

    static func friendlyMessage(for message: String) -> String {
        let lowercased = message.lowercased()

        if lowercased.contains("password authentication is not supported") {
            return String(localized: "This server does not accept password authentication. Use public key authentication or another supported method.")
        }

        if lowercased.contains("known hosts") || lowercased.contains("known_hosts") {
            return String(localized: "Unable to load the host key store. Quit the app, back up or remove known_hosts.json, then reconnect.")
        }

        if lowercased.contains("host key mismatch") {
            return String(localized: "The server's identity has changed. Disconnect and verify with your server administrator.")
        }

        if lowercased.contains("host key rejected") {
            return String(localized: "Connection aborted because the host key was not approved.")
        }

        if lowercased.contains("authentication") || lowercased.contains("auth failed") {
            return String(localized: "Check the username and password.")
        }

        if lowercased.contains("failed to load private key")
            || lowercased.contains("incorrect passphrase") {
            return String(
                localized: "Unable to load the private key. Check the key file path, permissions, and passphrase."
            )
        }

        if lowercased.contains("timed out") || lowercased.contains("timeout") {
            return String(localized: "Check the host, port, and network connection.")
        }

        if lowercased.contains("session closed") {
            return String(localized: "The connection was closed. Reconnect and try again.")
        }

        if lowercased.contains("permission denied") {
            // Only infer a write operation from the core error prefix, not a token in a path.
            if lowercased.hasPrefix("failed to upload")
                || lowercased.hasPrefix("failed to create directory") {
                return String(localized: "You do not have write permission on the remote side. Check the remote working directory.")
            }
            return String(localized: "You do not have permission to access this path on the remote side.")
        }

        if lowercased.contains("failed to create directory") {
            return String(localized: "Unable to create the remote working directory. Check the path and write permissions.")
        }

        if lowercased.contains("failed to upload") && lowercased.contains("no such file") {
            return String(localized: "The remote destination directory does not exist. Open a valid directory in the remote pane and try again.")
        }

        if lowercased.contains("not found") {
            return String(localized: "The file or directory was not found.")
        }

        return message
    }
}

extension Error {
    var dockBridgeUserMessage: String {
        if let error = self as? DockBridgeError {
            return error.userFriendlyMessage
        }
        return localizedDescription
    }

    var isConnectionLost: Bool {
        if let error = self as? DockBridgeError {
            if case .ConnectionLost = error { return true }
            if case .Other(let message) = error {
                return DockBridgeError.isConnectionLostMessage(message)
            }
            return false
        }
        // Non-DockBridge errors carry no typed category; match only what we
        // created ourselves so localized/system messages cannot be misread.
        return false
    }

    /// True when the error represents an authentication / key-passphrase failure.
    var isAuthenticationFailure: Bool {
        if let error = self as? DockBridgeError {
            switch error {
            case .AuthFailed, .PrivateKeyLoadFailed:
                return true
            // ConnectionLost is a transport failure, never an auth failure;
            // only untyped categories keep the message-based fallback.
            case .Other(let message), .Config(let message):
                return DockBridgeError.isAuthenticationMessage(message)
            default:
                return false
            }
        }
        return false
    }
}
