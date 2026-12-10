import Foundation

enum GoToPathResolver {
    enum LocalResolution: Equatable {
        case ignore
        case navigate(URL)
        case missing(String)
    }

    enum RemoteResolution: Equatable {
        case ignore
        case navigate(String)
        case invalid(String)
    }

    static func resolveLocal(
        _ input: String,
        homeDirectory: String = NSHomeDirectory(),
        directoryExists: (String) -> Bool = { path in
            var isDirectory: ObjCBool = false
            return FileManager.default.fileExists(atPath: path, isDirectory: &isDirectory)
                && isDirectory.boolValue
        }
    ) -> LocalResolution {
        guard !input.isEmpty else { return .ignore }

        var expanded = input
        if expanded == "~" {
            expanded = homeDirectory
        } else if expanded.hasPrefix("~/") {
            expanded = homeDirectory + String(expanded.dropFirst())
        }

        let url = URL(fileURLWithPath: expanded, isDirectory: true)
        return directoryExists(url.path) ? .navigate(url) : .missing(url.path)
    }

    static func resolveRemote(_ input: String) -> RemoteResolution {
        guard !input.isEmpty else { return .ignore }
        let normalized = input.hasPrefix("/") ? input : "/" + input
        if let directory = try? RemotePath.directoryPath(normalized) {
            return .navigate(directory)
        }
        return .invalid(normalized)
    }
}
