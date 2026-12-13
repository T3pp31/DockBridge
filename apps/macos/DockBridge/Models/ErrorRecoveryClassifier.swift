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
                isIdentifierCharacter: isEndpointIdentifierCharacter
            )
        }
        if endpointMatches.count == 1 { return endpointMatches[0] }

        let userHostMatches = profiles.filter {
            containsDelimitedToken(
                in: lowered,
                token: "\($0.username)@\($0.host)".lowercased(),
                isIdentifierCharacter: isEndpointIdentifierCharacter
            )
        }
        if userHostMatches.count == 1 { return userHostMatches[0] }

        let namedMatches = profiles.filter {
            !$0.name.isEmpty && containsDelimitedToken(
                in: lowered,
                token: $0.name.lowercased(),
                isIdentifierCharacter: isNameIdentifierCharacter
            )
        }
        if namedMatches.count == 1 { return namedMatches[0] }

        let hostMatches = profiles.filter {
            containsDelimitedToken(
                in: lowered,
                token: $0.host.lowercased(),
                isIdentifierCharacter: isEndpointIdentifierCharacter
            )
        }
        if hostMatches.count == 1 { return hostMatches[0] }

        return nil
    }

    private enum TokenBoundarySide: Equatable {
        case beforeToken
        case afterToken
    }

    private static func containsDelimitedToken(
        in text: String,
        token: String,
        isIdentifierCharacter: (String, String.Index, TokenBoundarySide) -> Bool
    ) -> Bool {
        guard !token.isEmpty else { return false }
        var searchStart = text.startIndex
        while searchStart < text.endIndex,
              let range = text.range(of: token, range: searchStart..<text.endIndex) {
            let startsAtBoundary = range.lowerBound == text.startIndex
                || !isIdentifierCharacter(text, text.index(before: range.lowerBound), .beforeToken)
            let endsAtBoundary = range.upperBound == text.endIndex
                || !isIdentifierCharacter(text, range.upperBound, .afterToken)
            if startsAtBoundary && endsAtBoundary {
                return true
            }
            searchStart = text.index(after: range.lowerBound)
        }
        return false
    }

    private static func isEndpointIdentifierCharacter(
        in text: String,
        at index: String.Index,
        side: TokenBoundarySide
    ) -> Bool {
        let character = text[index]
        if character == "." {
            if side == .beforeToken {
                guard index > text.startIndex else { return false }
                return isHostLabelCharacter(text[text.index(before: index)])
            }
            let afterIndex = text.index(after: index)
            guard afterIndex < text.endIndex else { return false }
            return isHostLabelCharacter(text[afterIndex])
        }
        return character.unicodeScalars.allSatisfy { scalar in
            CharacterSet.alphanumerics.contains(scalar)
                || scalar == "-"
                || scalar == "_"
        }
    }

    private static func isHostLabelCharacter(_ character: Character) -> Bool {
        character.unicodeScalars.allSatisfy { scalar in
            CharacterSet.alphanumerics.contains(scalar) || scalar == "-" || scalar == "_"
        }
    }

    private static func isNameIdentifierCharacter(
        in text: String,
        at index: String.Index,
        side: TokenBoundarySide
    ) -> Bool {
        text[index].unicodeScalars.allSatisfy { scalar in
            CharacterSet.alphanumerics.contains(scalar) || scalar == "_"
        }
    }
}
