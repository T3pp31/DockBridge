import CoreGraphics
import Darwin
import Foundation

guard CommandLine.arguments.count == 2, let pid = Int(CommandLine.arguments[1]),
      let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID)
          as? [[String: Any]] else {
    exit(2)
}

// Only inspect WindowServer metadata for the test process; do not capture screen contents.
let found = windows.contains { window in
    window[kCGWindowOwnerPID as String] as? Int == pid
        && window[kCGWindowLayer as String] as? Int == 0
}
exit(found ? 0 : 1)
