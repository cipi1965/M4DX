// SPDX-License-Identifier: LGPL-3.0-or-later
// The app's test, without a window on screen: draws every screen into PNG files, and with an ID turns M4DX on and off
// there through the same model the app uses. Usage: test PACKAGE OUT_FOLDER [ID of a test bottle or app]
import SwiftUI

@main struct Test {
    @MainActor static func draw(_ m: Model, _ name: String, _ out: String, dark: Bool = false) throws {
        let v = NSHostingView(rootView: RootView(model: m))
        v.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
        v.frame = NSRect(x: 0, y: 0, width: 520, height: 416)
        let w = NSWindow(contentRect: v.frame, styleMask: [.titled], backing: .buffered, defer: true) // never ordered in
        w.appearance = v.appearance; w.contentView = v
        v.layoutSubtreeIfNeeded()
        RunLoop.main.run(until: Date().addingTimeInterval(0.2))
        let r = v.bitmapImageRepForCachingDisplay(in: v.bounds)!
        v.cacheDisplay(in: v.bounds, to: r)
        try r.representation(using: .png, properties: [:])!.write(to: URL(filePath: "\(out)/\(name).png"))
    }

    @MainActor static func wait(_ m: Model) async { while m.busy != nil { try? await Task.sleep(for: .milliseconds(100)) } }

    @MainActor static func main() async throws {
        let a = CommandLine.arguments, out = a[2]
        NSApplication.shared.setActivationPolicy(.prohibited)
        var bad = 0
        func ok(_ c: Bool, _ what: String) { print(c ? "PASS" : "FAIL", what); if !c { bad += 1 } }
        let m = Model(payload: URL(filePath: a[1]))
        let lines = ["on\tcrossover\tSteam\tHellblade.exe\tSteam", "on\tcrossover\tHorizon Zero Dawn\t\tHorizon Zero Dawn",
                     "off\tsikarugir\tSatisfactory\t\t/Applications/Satisfactory.app", "no\tcrossover\tOld Games\ta 32-bit bottle\tOld Games"]
        m.items = lines.compactMap(Item.init)
        ok(m.items.count == 4, "the list is read")
        m.screen = .bottles; try draw(m, "1-bottles", out); try draw(m, "1-bottles-dark", out, dark: true)
        m.games = [Game(title: "Hellblade", exe: "HellbladeGame-Win64-Shipping.exe")]; m.game = m.games[0]
        m.screen = .turnOn(m.items[0]); try draw(m, "2-turn-on", out)
        m.checks = ["ok       Apple silicon", "ok       macOS 27.2.1", "ok       CrossOver 26.3",
                    "missing  Apple's Metal Shader Converter: install it from https://example.org"].compactMap(Check.init)
        ok(m.checks.map(\.ok) == [true, true, true, false], "the checks are read")
        m.screen = .setup; try draw(m, "3-setup", out)
        m.screen = .inUse(m.items[0]); try draw(m, "4-in-use", out)

        if a.count > 3 {
            let real = Model(payload: URL(filePath: a[1]))
            await real.start()
            ok(real.screen == .bottles, "this Mac is ready")
            guard let item = real.items.first(where: { $0.id == a[3] }) else { ok(false, "\(a[3]) is listed"); exit(1) }
            func now() -> Item? { real.items.first { $0.id == a[3] } }
            real.choose(URL(filePath: "/x/Test.exe")); real.turnOn(item); await wait(real)
            ok(real.error == nil && now()?.state == .on && now()?.note == "Test.exe", "on for one game \(real.error ?? "")")
            real.turnOn(item); await wait(real)
            ok(real.error != nil, "a failure is shown: \(real.error ?? "")"); real.error = nil
            real.turnOff(item); await wait(real)
            ok(real.error == nil && now()?.state == .off, "off \(real.error ?? "")")
            real.onlyOneGame = false; real.turnOn(item); await wait(real)
            ok(now()?.state == .on && now()?.note == "", "on for all of it")
            real.turnOff(item); await wait(real)
            ok(now()?.state == .off, "off again")
            ok(!(await real.report()).contains(NSHomeDirectory()), "the report leaves the home folder out")
        }
        exit(bad == 0 ? 0 : 1)
    }
}
