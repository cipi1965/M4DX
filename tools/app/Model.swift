// SPDX-License-Identifier: LGPL-3.0-or-later
// What the M4DX app knows and does. Everything that changes a bottle goes through the m4dx command in the package
// (tools/package/m4dx), so the app and the command behave the same.
import AppKit
import Observation

struct Item: Identifiable, Equatable, Sendable {
    enum State: String, Sendable { case on, off, broken, no }
    var state: State
    var isCrossOver: Bool
    var name: String
    var note: String // on: the only program it is on for, or nothing; no: why it can't be used
    var id: String

    init?(line: String) {
        let f = line.split(separator: "\t", omittingEmptySubsequences: false).map(String.init)
        guard f.count == 5, let s = State(rawValue: f[0]) else { return nil }
        state = s; isCrossOver = f[1] == "crossover"; name = f[2]; note = f[3]; id = f[4]
    }

    var whole: String { isCrossOver ? "the whole bottle" : "the whole app" }
    var detail: String {
        let text = switch state {
        case .on: note.isEmpty ? "On for \(whole)" : "On, only for \(note)"
        case .off: "Off"
        case .broken: "Not finished. Turn it off to put everything back"
        case .no: "Can’t be used: \(note)"
        }
        return "\(isCrossOver ? "CrossOver" : "Sikarugir") · \(text)"
    }

    /// The prefix's drive C.
    var driveC: URL {
        isCrossOver
            ? FileManager.default.homeDirectoryForCurrentUser.appending(path: "Library/Application Support/CrossOver/Bottles/\(id)/drive_c")
            : URL(filePath: id).appending(path: "Contents/SharedSupport/prefix/drive_c")
    }
}

/// One line of `m4dx check`.
struct Check: Identifiable, Equatable, Sendable {
    var ok: Bool
    var title: String
    var id: String { title }
    var isConverter: Bool { title.contains("Metal Shader Converter") }

    init?(line: String) {
        let f = line.split(separator: " ", maxSplits: 1).map { $0.trimmingCharacters(in: .whitespaces) }
        guard f.count == 2, ["ok", "missing", "warning"].contains(f[0]) else { return nil }
        ok = f[0] != "missing"
        if f[1].contains("Metal Shader Converter") { title = ok ? "Apple’s Metal Shader Converter" : "Metal Shader Converter isn’t installed" }
        else if f[1] == "Apple silicon" { title = "Mac with Apple silicon" }
        else { title = ok ? f[1] : "Missing: \(f[1])" }
    }
}

struct Game: Identifiable, Hashable, Sendable {
    var title: String
    var exe: String
    var id: String { exe.lowercased() }
}

struct Command: Sendable {
    var script: URL

    struct Result: Sendable { var ok: Bool; var text: String }

    func run(_ args: String...) async -> Result {
        await withCheckedContinuation { done in
            DispatchQueue.global(qos: .userInitiated).async {
                let p = Process(), pipe = Pipe()
                p.executableURL = URL(filePath: "/bin/bash")
                p.arguments = [script.path(percentEncoded: false)] + args
                p.standardOutput = pipe; p.standardError = pipe; p.standardInput = FileHandle.nullDevice
                do { try p.run() } catch { done.resume(returning: Result(ok: false, text: error.localizedDescription)); return }
                let data = (try? pipe.fileHandleForReading.readToEnd()) ?? nil
                p.waitUntilExit()
                done.resume(returning: Result(ok: p.terminationStatus == 0, text: String(decoding: data ?? Data(), as: UTF8.self)))
            }
        }
    }
}

@MainActor @Observable final class Model {
    enum Screen: Equatable { case loading, bottles, setup, turnOn(Item), inUse(Item) }

    var screen = Screen.loading
    var items: [Item] = []
    var checks: [Check] = []
    var games: [Game] = []
    var game: Game?
    var onlyOneGame = true
    var busy: String? // the ID being changed
    var error: String?
    let version: String
    private let command: Command
    private var waiting: Task<Void, Never>?

    init(payload: URL) {
        command = Command(script: payload.appending(path: "m4dx"))
        version = (try? String(contentsOf: payload.appending(path: "VERSION"), encoding: .utf8))?
            .trimmingCharacters(in: .whitespacesAndNewlines) ?? "unknown"
    }

    func start() async {
        await check()
        // A new app brings new files: the bottles that use M4DX get them too, as both halves must be of one version.
        if items.contains(where: { $0.state == .on }) {
            let r = await command.run("update")
            if !r.ok { error = Self.message(r.text) }
        }
    }

    func check() async {
        let r = await command.run("check")
        checks = r.text.split(separator: "\n").compactMap { Check(line: String($0)) }
        await reload()
        screen = r.ok ? .bottles : .setup
    }

    func reload() async {
        items = await command.run("list", "--plain").text.split(separator: "\n").compactMap { Item(line: String($0)) }
    }

    func askTurnOn(_ item: Item) {
        games = []; game = nil; onlyOneGame = true
        screen = .turnOn(item)
        Task {
            let drive = item.driveC
            let found = await Task.detached { GameFinder.games(in: drive) }.value
            guard screen == .turnOn(item) else { return }
            games = found
            if game == nil { game = found.first }
            if found.isEmpty && game == nil { onlyOneGame = false }
        }
    }

    func choose(_ url: URL) {
        let g = Game(title: url.deletingPathExtension().lastPathComponent, exe: url.lastPathComponent)
        if !games.contains(where: { $0.id == g.id }) { games.append(g) }
        game = games.first { $0.id == g.id }
        onlyOneGame = true
    }

    func turnOn(_ item: Item) {
        let only = onlyOneGame ? game?.exe : nil
        change(item) { c in
            if let only { await c.run("on", item.id, "--game", only) } else { await c.run("on", item.id) }
        }
    }

    func turnOff(_ item: Item) { change(item) { await $0.run("off", item.id) } }

    func cancel() { waiting?.cancel(); waiting = nil; busy = nil; screen = .bottles }

    private func change(_ item: Item, _ action: @escaping @Sendable (Command) async -> Command.Result) {
        guard busy == nil else { return }
        busy = item.id
        waiting = Task {
            while await command.run("running", item.id).ok {
                if Task.isCancelled { return }
                screen = .inUse(item)
                try? await Task.sleep(for: .seconds(1))
            }
            if Task.isCancelled { return }
            waiting = nil // from here on it can't be cancelled
            screen = .bottles
            let r = await action(command)
            await reload()
            busy = nil
            if !r.ok { error = Self.message(r.text) }
        }
    }

    /// The command's own message, without its name in front.
    static func message(_ text: String) -> String {
        let lines = text.split(separator: "\n").map { $0.replacingOccurrences(of: "m4dx: ", with: "") }
        return lines.isEmpty ? "M4DX couldn’t do that." : lines.joined(separator: "\n")
    }

    /// For a problem report: no file contents, and the home folder is left out.
    func report() async -> String {
        let p = ProcessInfo.processInfo
        let check = await command.run("check").text, list = await command.run("list").text
        return """
        M4DX \(version)
        macOS \(p.operatingSystemVersionString), \(p.physicalMemory >> 30) GB memory

        \(check)
        \(list)
        """.replacingOccurrences(of: NSHomeDirectory(), with: "~")
    }
}

/// Programs in a prefix that may be games. Only a suggestion: any program can be chosen by hand.
enum GameFinder {
    static let notGames = ["unins", "setup", "install", "crash", "redist", "report", "helper", "service", "update", "launcher",
                           "webhelper", "dxsetup", "dotnet", "touchup", "cleanup", "config", "benchmark"]
    static let notFolders: Set<String> = ["windows", "users", "programdata", "common files", "internet explorer", "windows media player",
                                          "windows nt", "steam", "steamworks shared", "_commonredist", "redist", "engine", "epic games launcher"]

    static func games(in drive: URL) -> [Game] {
        var folders: [URL] = []
        let p86 = drive.appending(path: "Program Files (x86)"), p64 = drive.appending(path: "Program Files")
        for base in [p86.appending(path: "Steam/steamapps/common"), p64.appending(path: "Epic Games"), drive.appending(path: "GOG Games"),
                     p86.appending(path: "GOG Galaxy/Games"), p64, p86, drive] { folders += subfolders(base) }
        var found: [Game] = [], seen = Set<String>()
        for f in folders where !["program files", "program files (x86)", "gog games", "epic games", "gog galaxy"].contains(f.lastPathComponent.lowercased()) {
            guard let exe = mainProgram(in: f) else { continue }
            if seen.insert(exe.lowercased()).inserted { found.append(Game(title: f.lastPathComponent, exe: exe)) }
        }
        return found.sorted { $0.title.localizedStandardCompare($1.title) == .orderedAscending }
    }

    private static func subfolders(_ url: URL) -> [URL] {
        ((try? FileManager.default.contentsOfDirectory(at: url, includingPropertiesForKeys: [.isDirectoryKey], options: .skipsHiddenFiles)) ?? [])
            .filter { (try? $0.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) == true && !notFolders.contains($0.lastPathComponent.lowercased()) }
    }

    /// Unreal's "-Shipping" program if there is one (the one next to it only starts it), else the biggest.
    private static func mainProgram(in folder: URL) -> String? {
        guard let e = FileManager.default.enumerator(at: folder, includingPropertiesForKeys: [.fileSizeKey], options: .skipsHiddenFiles) else { return nil }
        var best: (name: String, size: Int)?
        for case let u as URL in e {
            if e.level > 6 { e.skipDescendants() }
            let name = u.lastPathComponent, low = name.lowercased()
            if notFolders.contains(low) { e.skipDescendants(); continue }
            guard low.hasSuffix(".exe"), !notGames.contains(where: low.contains) else { continue }
            if low.hasSuffix("-shipping.exe") { return name }
            let size = (try? u.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
            if size > best?.size ?? 0 { best = (name, size) }
        }
        return best?.name
    }
}
