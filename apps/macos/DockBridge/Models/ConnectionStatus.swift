import Foundation

enum ConnectionStatus: Equatable {
    case disconnected
    case connecting(endpoint: String)
    case connected(endpoint: String)

    var isConnected: Bool {
        if case .connected = self { true } else { false }
    }

    var isConnecting: Bool {
        if case .connecting = self { true } else { false }
    }

    var endpointLabel: String? {
        switch self {
        case .disconnected:
            return nil
        case .connecting(let endpoint), .connected(let endpoint):
            return endpoint
        }
    }

    var statusTitle: String {
        switch self {
        case .disconnected:
            return String(localized: "Disconnected")
        case .connecting:
            return String(localized: "Connecting…")
        case .connected(let endpoint):
            let format = String(localized: "Connected: %@")
            return String(format: format, endpoint)
        }
    }
}

enum ErrorRecoveryKind {
    case none
    case reconnect
    case editConnection
    case showInQueue
}

/// Classifies user-facing failures into the recovery action that best matches their cause.
enum ErrorRecoveryClassifier {
    static func recoveryKind(for message: String, isDisconnected: Bool) -> ErrorRecoveryKind {
        let lowered = message.lowercased()
        let localizedAuthenticationMessages = [
            String(localized: "Check the username and password."),
            String(localized: "Select the private key with Browse…. A security-scoped bookmark is required."),
            String(localized: "Access to the private key was denied. Open the connection settings and use Browse… to select the key again."),
        ]
        if localizedAuthenticationMessages.contains(message) {
            return .editConnection
        }
        // Auth / credential failures only — not filesystem "permission denied".
        if lowered.contains("authentication")
            || lowered.contains("auth failed")
            || lowered.contains("username and password")
            || lowered.contains("passphrase")
            || lowered.contains("credentials")
            || lowered.contains("private key")
            || (lowered.contains("password") && !lowered.contains("write permission")) {
            return .editConnection
        }
        let localizedTransferMessages = [
            String(localized: "You do not have write permission on the remote side. Check the remote working directory."),
            String(localized: "Unable to create the remote working directory. Check the path and write permissions."),
            String(localized: "The remote destination directory does not exist. Open a valid directory in the remote pane and try again."),
        ]
        if localizedTransferMessages.contains(message) {
            return .showInQueue
        }
        // Transfer-oriented failures → reveal the queue (Retry lives there).
        if lowered.contains("upload")
            || lowered.contains("download")
            || lowered.contains("transfer")
            || lowered.contains("write permission")
            || lowered.contains("destination directory") {
            return .showInQueue
        }
        if isDisconnected {
            return .reconnect
        }
        return .none
    }

    static func profileMentioned(
        in message: String?,
        profiles: [ConnectionProfile]
    ) -> ConnectionProfile? {
        guard let message, !message.isEmpty else { return nil }
        let lowered = message.lowercased()

        let endpointMatches = profiles.filter {
            lowered.contains($0.endpointLabel.lowercased())
        }
        if endpointMatches.count == 1 { return endpointMatches[0] }

        let userHostMatches = profiles.filter {
            lowered.contains("\($0.username)@\($0.host)".lowercased())
        }
        if userHostMatches.count == 1 { return userHostMatches[0] }

        let namedMatches = profiles.filter {
            !$0.name.isEmpty && lowered.contains($0.name.lowercased())
        }
        if namedMatches.count == 1 { return namedMatches[0] }

        let hostMatches = profiles.filter {
            lowered.contains($0.host.lowercased())
        }
        if hostMatches.count == 1 { return hostMatches[0] }

        return nil
    }
}
