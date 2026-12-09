import Foundation

/// How transfers should treat an existing destination file.
///
/// `ask` is resolved by the Swift UI into `ResolvedTransferOverwritePolicy`
/// before calling the bridge. Only `replace` or `failIfExists` can cross UniFFI
/// to the Rust transfer engine.
enum TransferOverwritePolicy: String, Codable, CaseIterable, Sendable {
    case replace
    case failIfExists
    case ask

    var label: String {
        switch self {
        case .replace: return String(localized: "Replace")
        case .failIfExists: return String(localized: "Fail if exists")
        case .ask: return String(localized: "Ask")
        }
    }

    func resolvedForBridge() throws -> ResolvedTransferOverwritePolicy {
        switch self {
        case .replace:
            return .replace
        case .failIfExists:
            return .failIfExists
        case .ask:
            throw DockBridgeError.Config(
                message: "Unresolved overwrite policy '.ask' must be resolved to '.replace' or '.failIfExists' before transfer."
            )
        }
    }
}

/// Overwrite policy already resolved by the UI and safe to pass to the Rust
/// transfer engine. Excludes `.ask` so an unconfirmed prompt can never degrade
/// into an unconditional replace (issue #1376).
enum ResolvedTransferOverwritePolicy: String, Equatable, Sendable {
    case replace
    case failIfExists
}

enum TransferOverwritePrecheck: Equatable, Sendable {
    case perform(ResolvedTransferOverwritePolicy)
    case rejectExistingDestination
    case askUser
}

/// Maps the user-facing overwrite policy and destination pre-check to a bridge-safe action.
/// Missing or indeterminate destinations never degrade into an unconditional overwrite.
enum TransferOverwritePlanner {
    static func requiresDestinationCheck(_ policy: TransferOverwritePolicy) -> Bool {
        switch policy {
        case .replace:
            return false
        case .failIfExists, .ask:
            return true
        }
    }

    static func precheck(
        policy: TransferOverwritePolicy,
        destinationExists: Bool?
    ) -> TransferOverwritePrecheck {
        switch policy {
        case .replace:
            return .perform(.replace)
        case .failIfExists:
            if destinationExists == true {
                return .rejectExistingDestination
            }
            if destinationExists == nil {
                return .askUser
            }
            return .perform(.failIfExists)
        case .ask:
            return destinationExists == false ? .perform(.failIfExists) : .askUser
        }
    }
}
