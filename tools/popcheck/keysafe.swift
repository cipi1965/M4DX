// SPDX-License-Identifier: LGPL-3.0-or-later
// keysafe PID KEYCODE HOLD_MS COUNT: presses a macOS virtual keycode COUNT times, holding it HOLD_MS each time,
// but only while the app with that PID is frontmost. Before every key down and key up it checks
// NSWorkspace.frontmostApplication; if the game isn't frontmost, nothing is sent (a held key gets its key up
// anyway, so a key is never left stuck down). Exit status: 0 all presses sent, 2 some skipped, 1 usage.
// keysafe PID click@X,Y HOLD_MS COUNT: the same for a left click at screen point X,Y (global display
// coordinates, origin top-left): moves the cursor there, then clicks. Used for menus whose keyboard focus
// starts on a different entry each launch (HZD's main menu).
// Build: swiftc -O -o ~/Developer/toolchains/keysafe tools/popcheck/keysafe.swift
// Needs Accessibility permission for the calling terminal (posting events).
import AppKit
import CoreGraphics

let a = CommandLine.arguments
func usage() -> Never {
    FileHandle.standardError.write("usage: keysafe PID KEYCODE|click@X,Y HOLD_MS COUNT\n".data(using: .utf8)!)
    exit(1)
}
guard a.count == 5, let pid = pid_t(a[1]), let holdMs = UInt32(a[3]), let count = Int(a[4]) else { usage() }

enum Action { case key(CGKeyCode), click(CGPoint) }
let action: Action
if a[2].hasPrefix("click@") {
    let xy = a[2].dropFirst(6).split(separator: ",").compactMap { Double($0) }
    guard xy.count == 2 else { usage() }
    action = .click(CGPoint(x: xy[0], y: xy[1]))
} else if let k = CGKeyCode(a[2]) {
    action = .key(k)
} else { usage() }

func frontmost() -> Bool {
    // frontmostApplication is refreshed through the run loop; spin it briefly so the answer is current.
    RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.01))
    return NSWorkspace.shared.frontmostApplication?.processIdentifier == pid
}

let src = CGEventSource(stateID: .hidSystemState)
func post(_ down: Bool) {
    switch action {
    case .key(let k):
        CGEvent(keyboardEventSource: src, virtualKey: k, keyDown: down)?.postToPid(pid)
    case .click(let p):
        if down {
            CGWarpMouseCursorPosition(p)
            CGEvent(mouseEventSource: src, mouseType: .mouseMoved, mouseCursorPosition: p, mouseButton: .left)?.postToPid(pid)
            usleep(150_000)   // let the game see the hover before the press
        }
        CGEvent(mouseEventSource: src, mouseType: down ? .leftMouseDown : .leftMouseUp,
                mouseCursorPosition: p, mouseButton: .left)?.postToPid(pid)
    }
}

var skipped = 0
for i in 0..<count {
    if !frontmost() { skipped += 1; FileHandle.standardError.write("keysafe: pid \(pid) not frontmost, skipped\n".data(using: .utf8)!); continue }
    post(true)
    // Hold in short steps; stop early if focus leaves the game. The release only goes to the game's PID.
    var held: UInt32 = 0
    while held < holdMs {
        let step = min(50, holdMs - held)
        usleep(step * 1000); held += step
        if !frontmost() { break }
    }
    post(false)
    if i + 1 < count { usleep(100_000) }
}
exit(skipped == 0 ? 0 : 2)
