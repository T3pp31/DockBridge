import Darwin
import Foundation

enum SecureLocalFileReaderError: LocalizedError {
    case readFailed(String)
    case symlinkNotAllowed
    case ownerMismatch
    case insecurePermissions
    case fileTooLarge

    var errorDescription: String? {
        switch self {
        case .readFailed(let message):
            return message
        case .symlinkNotAllowed:
            return String(localized: "Refusing to follow symbolic link.")
        case .ownerMismatch:
            return String(localized: "File is not owned by the current user.")
        case .insecurePermissions:
            return String(localized: "File has insecure permissions.")
        case .fileTooLarge:
            return String(localized: "File is too large.")
        }
    }
}

enum SecureLocalFilePermissionsError: LocalizedError {
    case repairFailed(String)
    case symlinkNotAllowed

    var errorDescription: String? {
        switch self {
        case .repairFailed(let message):
            return message
        case .symlinkNotAllowed:
            return String(localized: "Refusing to follow symbolic link.")
        }
    }
}

enum SecureLocalFilePermissions {
    /// Sets `0600` without following a symbolic link, including a link swapped
    /// in after validation. `fchmodat` does not need read permission, so an
    /// owner-unreadable store can still be repaired (issue #1377).
    static func setSecurePermissions(for url: URL) throws {
        let path = url.path

        var linkStat = stat()
        guard lstat(path, &linkStat) == 0 else {
            throw SecureLocalFilePermissionsError.repairFailed(String(cString: strerror(errno)))
        }
        let fileType = linkStat.st_mode & S_IFMT
        guard fileType != S_IFLNK else {
            throw SecureLocalFilePermissionsError.symlinkNotAllowed
        }
        guard fileType == S_IFREG else {
            throw SecureLocalFilePermissionsError.repairFailed("not a regular file")
        }

        guard fchmodat(AT_FDCWD, path, mode_t(0o600), AT_SYMLINK_NOFOLLOW) == 0 else {
            throw SecureLocalFilePermissionsError.repairFailed(String(cString: strerror(errno)))
        }
    }
}

enum SecureLocalFileReader {
    /// Local JSON stores are small; this limit prevents pathological files and
    /// files growing during the read from exhausting memory.
    private static let maxFileSizeBytes: UInt64 = 5 * 1024 * 1024

    static func readData(from url: URL) throws -> Data {
        try readData(from: url, readBytes: Darwin.read)
    }

    static func readData(
        from url: URL,
        readBytes: (Int32, UnsafeMutableRawPointer?, Int) -> Int
    ) throws -> Data {
        let path = url.path

        var linkStat = stat()
        if lstat(path, &linkStat) != 0 {
            throw SecureLocalFileReaderError.readFailed(String(cString: strerror(errno)))
        }

        if (linkStat.st_mode & S_IFMT) == S_IFLNK {
            throw SecureLocalFileReaderError.symlinkNotAllowed
        }

        // FIFOs/devices can block forever on open or read; only regular
        // files are eligible (issue #692).
        guard (linkStat.st_mode & S_IFMT) == S_IFREG else {
            throw SecureLocalFileReaderError.readFailed("not a regular file")
        }

        let fd = open(path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK)
        guard fd >= 0 else {
            let openError = errno
            if openError == ELOOP {
                throw SecureLocalFileReaderError.symlinkNotAllowed
            }
            throw SecureLocalFileReaderError.readFailed(String(cString: strerror(openError)))
        }
        defer { close(fd) }

        var fileStat = stat()
        guard fstat(fd, &fileStat) == 0 else {
            throw SecureLocalFileReaderError.readFailed(String(cString: strerror(errno)))
        }

        guard (fileStat.st_mode & S_IFMT) == S_IFREG else {
            throw SecureLocalFileReaderError.readFailed("not a regular file")
        }

        let effectiveUID = geteuid()
        if fileStat.st_uid != effectiveUID {
            throw SecureLocalFileReaderError.ownerMismatch
        }

        let mode = fileStat.st_mode & 0o777
        guard mode == 0o600 || mode == 0o400 else {
            throw SecureLocalFileReaderError.insecurePermissions
        }

        if fileStat.st_size > maxFileSizeBytes {
            throw SecureLocalFileReaderError.fileTooLarge
        }

        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        var totalBytesRead: UInt64 = 0
        while true {
            let bytesRead = readBytes(fd, &buffer, buffer.count)
            if bytesRead < 0 {
                let readError = errno
                if readError == EINTR {
                    continue
                }
                throw SecureLocalFileReaderError.readFailed(String(cString: strerror(readError)))
            }
            if bytesRead == 0 {
                break
            }
            totalBytesRead += UInt64(bytesRead)
            if totalBytesRead > maxFileSizeBytes {
                throw SecureLocalFileReaderError.fileTooLarge
            }
            data.append(buffer, count: bytesRead)
        }

        return data
    }
}
