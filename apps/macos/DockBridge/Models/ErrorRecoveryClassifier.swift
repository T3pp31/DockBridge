import Foundation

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
            containsDelimitedToken(
                in: lowered,
                token: $0.endpointLabel.lowercased(),
                kind: .endpoint
            )
        }
        if endpointMatches.count == 1 { return endpointMatches[0] }

        let userHostMatches = profiles.filter {
            containsDelimitedToken(
                in: lowered,
                token: "\($0.username)@\($0.host)".lowercased(),
                kind: .endpoint
            )
        }
        if userHostMatches.count == 1 { return userHostMatches[0] }

        let namedMatches = profiles.filter {
            !$0.name.isEmpty && containsDelimitedToken(
                in: lowered,
                token: $0.name.lowercased(),
                kind: .profileName
            )
        }
        if namedMatches.count == 1 { return namedMatches[0] }

        let hostMatches = profiles.filter {
            containsDelimitedToken(
                in: lowered,
                token: $0.host.lowercased(),
                kind: .endpoint
            )
        }
        if hostMatches.count == 1 { return hostMatches[0] }

        return nil
    }

    private enum TokenBoundarySide: Equatable {
        case beforeToken
        case afterToken
    }

    private enum TokenKind {
        case endpoint
        case profileName
    }

    private static func containsDelimitedToken(
        in text: String,
        token: String,
        kind: TokenKind
    ) -> Bool {
        guard !token.isEmpty else { return false }
        var searchStart = text.startIndex
        while searchStart < text.endIndex,
              let range = text.range(of: token, range: searchStart..<text.endIndex) {
            let startsAtBoundary = range.lowerBound == text.startIndex
                || !isTokenIdentifierCharacter(in: text, at: text.index(before: range.lowerBound), side: .beforeToken, kind: kind)
            let endsAtBoundary = range.upperBound == text.endIndex
                || !isTokenIdentifierCharacter(in: text, at: range.upperBound, side: .afterToken, kind: kind)
            if startsAtBoundary && endsAtBoundary {
                return true
            }
            searchStart = text.index(after: range.lowerBound)
        }
        return false
    }

    private static func isTokenIdentifierCharacter(
        in text: String,
        at index: String.Index,
        side: TokenBoundarySide,
        kind: TokenKind
    ) -> Bool {
        let character = text[index]
        if character == ".", kind == .endpoint {
            if side == .beforeToken {
                guard index > text.startIndex else { return false }
                return isASCIILabelCharacter(text[text.index(before: index)], allowsHyphen: true)
            }
            let afterIndex = text.index(after: index)
            guard afterIndex < text.endIndex else { return false }
            return isASCIILabelCharacter(text[afterIndex], allowsHyphen: true)
        }
        return isASCIILabelCharacter(character, allowsHyphen: kind == .endpoint)
    }

    private static func isASCIILabelCharacter(_ character: Character, allowsHyphen: Bool) -> Bool {
        character.unicodeScalars.allSatisfy { scalar in
            switch scalar.value {
            case 48...57, 65...90, 97...122, 95:
                return true
            case 45:
                return allowsHyphen
            default:
                return false
            }
        }
    }
}
