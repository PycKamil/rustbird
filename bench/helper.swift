// Long-lived helper for bench.py. Reads commands on stdin, one per line,
// and answers with one line on stdout, so its own start-up cost never
// lands inside a measurement.
//
//   window <pid> [timeout_s]  -> "window" once <pid> owns an on-screen,
//                                normal-layer window of at least 200x200,
//                                or "timeout"
//   quit <pid>                -> "sent" after a quit Apple event is sent
//                                to exactly that process (never by bundle
//                                id, so an already-running copy of the
//                                same app is untouched), else "noapp"
import AppKit
import CoreGraphics
import Foundation

setvbuf(stdout, nil, _IOLBF, 0)

func hasWindow(_ pid: pid_t) -> Bool {
    let opts: CGWindowListOption = [.optionOnScreenOnly, .excludeDesktopElements]
    guard let list = CGWindowListCopyWindowInfo(opts, kCGNullWindowID) as? [[String: Any]] else {
        return false
    }
    for w in list {
        guard let owner = w[kCGWindowOwnerPID as String] as? Int32, owner == pid else { continue }
        guard (w[kCGWindowLayer as String] as? Int ?? -1) == 0 else { continue }
        if let b = w[kCGWindowBounds as String] as? [String: Any],
           let width = b["Width"] as? Double, let height = b["Height"] as? Double,
           width >= 200, height >= 200 {
            return true
        }
    }
    return false
}

while let line = readLine() {
    let parts = line.split(separator: " ")
    guard parts.count >= 2, let pid = Int32(parts[1]) else {
        print("err")
        continue
    }
    switch parts[0] {
    case "window":
        let timeout = parts.count > 2 ? (Double(parts[2]) ?? 60) : 60
        let start = Date()
        var found = false
        while Date().timeIntervalSince(start) < timeout {
            if hasWindow(pid) {
                found = true
                break
            }
            usleep(5_000)
        }
        print(found ? "window" : "timeout")
    case "quit":
        if let app = NSRunningApplication(processIdentifier: pid) {
            _ = app.terminate()
            print("sent")
        } else {
            print("noapp")
        }
    default:
        print("err")
    }
}
