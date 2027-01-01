// SPDX-License-Identifier: LGPL-3.0-or-later
// The M4DX app's windows, as designed ("M4DX Mac app" in FigCraft): bottles, turn on, setup, in use.
import SwiftUI
import UniformTypeIdentifiers

let appVersion = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "?"
let converterPage = URL(string: "https://developer.apple.com/metal/shader-converter/")!

/// Light: the design's soft grey, so that the white cards stand out.
let pageColor = NSColor(name: nil) { a in
    a.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua ? .windowBackgroundColor : NSColor(srgbRed: 0.961, green: 0.961, blue: 0.969, alpha: 1)
}

struct RootView: View {
    @Bindable var model: Model

    var body: some View {
        Group {
            switch model.screen {
            case .loading: ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            case .bottles: BottlesView(model: model)
            case .setup: SetupView(model: model)
            case .turnOn(let item): TurnOnView(model: model, item: item)
            case .inUse(let item): InUseView(model: model, item: item)
            }
        }
        .frame(width: 520, height: 416)
        .background(Color(nsColor: pageColor))
        .alert("That didn’t work", isPresented: Binding(get: { model.error != nil }, set: { if !$0 { model.error = nil } })) {
            Button("OK") {}
        } message: { Text(model.error ?? "") }
    }
}

/// A heading, a line below it, the content, and the buttons at the bottom.
struct Page<Content: View, Footer: View>: View {
    var title: String
    var intro: String?
    @ViewBuilder var content: Content
    @ViewBuilder var footer: Footer

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(title).font(.title2.weight(.semibold)).accessibilityAddTraits(.isHeader)
            if let intro { Text(intro).foregroundStyle(.secondary).padding(.top, 4) }
            content.padding(.top, 16)
            Spacer(minLength: 12)
            HStack(spacing: 12) { footer }.controlSize(.large)
        }
        .padding(20)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}

struct Card: ViewModifier {
    var selected = false
    func body(content: Content) -> some View {
        content.background(Color(nsColor: .controlBackgroundColor), in: .rect(cornerRadius: 10))
            .overlay { RoundedRectangle(cornerRadius: 10).strokeBorder(selected ? Color.accentColor : Color(nsColor: .separatorColor), lineWidth: selected ? 2 : 1) }
    }
}

struct BottlesView: View {
    var model: Model

    var body: some View {
        Page(title: "Your games and bottles", intro: "Turn M4DX on, then start your game as usual.") {
            ScrollView {
                VStack(spacing: 0) {
                    ForEach(model.items) { item in
                        BottleRow(model: model, item: item)
                        if item.id != model.items.last?.id { Divider().padding(.leading, 16) }
                    }
                }
            }
            .scrollBounceBehavior(.basedOnSize)
            .frame(height: min(CGFloat(max(model.items.count, 1)) * 61 - 1, 240))
            .overlay { if model.items.isEmpty { Text("No bottles yet").foregroundStyle(.secondary) } }
            .clipShape(.rect(cornerRadius: 10))
            .modifier(Card())
            Text("Turning M4DX off puts everything back as it was.").font(.callout).foregroundStyle(.secondary).padding(.top, 8)
        } footer: {
            Text("M4DX \(appVersion) (test version)").help("Build \(model.version)").font(.callout).foregroundStyle(.secondary)
            Spacer()
            Button("Save Report…") { Task { await saveReport() } }
        }
    }

    private func saveReport() async {
        let text = await model.report()
        let panel = NSSavePanel()
        panel.nameFieldStringValue = "M4DX report.txt"
        panel.allowedContentTypes = [.plainText]
        guard await panel.begin() == .OK, let url = panel.url else { return }
        do { try text.write(to: url, atomically: true, encoding: .utf8) } catch { model.error = error.localizedDescription }
    }
}

struct BottleRow: View {
    var model: Model
    var item: Item

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: 2) {
                Text(item.name).fontWeight(.semibold)
                Text(item.detail).font(.callout).foregroundStyle(.secondary)
            }
            .lineLimit(1)
            Spacer()
            if model.busy == item.id { ProgressView().controlSize(.small) }
            else if item.state != .no {
                Toggle("M4DX for \(item.name)", isOn: Binding(get: { item.state != .off }, set: { $0 ? model.askTurnOn(item) : model.turnOff(item) }))
                    .toggleStyle(.switch).labelsHidden().disabled(model.busy != nil)
            }
        }
        .padding(.horizontal, 16)
        .frame(height: 60)
    }
}

struct TurnOnView: View {
    @Bindable var model: Model
    var item: Item
    @State private var choosing = false

    var body: some View {
        Page(title: "Turn on M4DX for “\(item.name)”") {
            VStack(spacing: 16) {
                Choice(title: "Only one game", detail: item.isCrossOver ? "Everything else in the bottle stays as it is." : "Everything else in the app stays as it is.",
                       selected: model.onlyOneGame, select: { model.onlyOneGame = true }) {
                    Menu(model.game?.title ?? "Choose a game") {
                        ForEach(model.games) { g in Button(g.title) { model.game = g; model.onlyOneGame = true } }
                        Divider()
                        Button("Choose Another Program…") { choosing = true }
                    }
                    .frame(width: 290, alignment: .leading)
                    if let g = model.game { Text(g.exe).font(.callout).foregroundStyle(.secondary) }
                }
                Choice(title: item.isCrossOver ? "The whole bottle" : "The whole app",
                       detail: "For every DirectX 12 game in it. DirectX 11 games in this \(item.isCrossOver ? "bottle" : "app") won’t start while M4DX is on.",
                       selected: !model.onlyOneGame, select: { model.onlyOneGame = false }) {}
            }
        } footer: {
            Spacer()
            Button("Cancel") { model.cancel() }.keyboardShortcut(.cancelAction)
            Button("Turn On") { model.turnOn(item) }.buttonStyle(.borderedProminent).keyboardShortcut(.defaultAction)
                .disabled(model.onlyOneGame && model.game == nil)
        }
        .fileImporter(isPresented: $choosing, allowedContentTypes: [UTType(filenameExtension: "exe") ?? .data]) { r in
            if case .success(let url) = r { model.choose(url) }
        }
        .fileDialogDefaultDirectory(item.driveC)
    }
}

struct Choice<Extra: View>: View {
    var title: String
    var detail: String
    var selected: Bool
    var select: () -> Void
    @ViewBuilder var extra: Extra

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: selected ? "largecircle.fill.circle" : "circle").font(.title3)
                .foregroundStyle(selected ? Color.accentColor : .secondary).accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 4) {
                Button(action: select) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(title).fontWeight(.semibold)
                        Text(detail).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading).contentShape(.rect)
                }
                .buttonStyle(.plain).accessibilityAddTraits(selected ? .isSelected : [])
                VStack(alignment: .leading, spacing: 8) { extra }.padding(.top, 4)
            }
        }
        .padding(16)
        .modifier(Card(selected: selected))
    }
}

struct SetupView: View {
    var model: Model
    private var missing: [Check] { model.checks.filter { !$0.ok } }
    private var needsConverter: Bool { missing.contains(where: \.isConverter) }

    var body: some View {
        Page(title: missing.count == 1 ? "One thing is missing" : "Some things are missing",
             intro: needsConverter ? "M4DX needs a free tool from Apple to convert the games’ shaders." : "M4DX can’t run on this Mac yet.") {
            VStack(alignment: .leading, spacing: 0) {
                ForEach(model.checks) { c in
                    HStack(alignment: .top, spacing: 12) {
                        Image(systemName: c.ok ? "checkmark.circle.fill" : "exclamationmark.circle.fill").font(.title3)
                            .foregroundStyle(c.ok ? .green : .red).accessibilityLabel(c.ok ? "OK" : "Missing")
                        VStack(alignment: .leading, spacing: 2) {
                            Text(c.title).fontWeight(c.ok ? .regular : .semibold)
                            if c.isConverter && !c.ok {
                                Text("Download it from Apple, open the installer, then come back here.").font(.callout).foregroundStyle(.secondary)
                            }
                        }
                    }
                    .padding(.horizontal, 16).padding(.vertical, 13)
                    if c.id != model.checks.last?.id { Divider().padding(.leading, 16) }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .modifier(Card())
        } footer: {
            Spacer()
            Button("Check Again") { Task { await model.check() } }
            if needsConverter {
                Link("Open Apple’s Page", destination: converterPage).buttonStyle(.borderedProminent)
            }
        }
    }
}

struct InUseView: View {
    var model: Model
    var item: Item

    var body: some View {
        Page(title: "“\(item.name)” is in use", intro: "Close its programs first. Save your game before you do.") {
            VStack(alignment: .leading, spacing: 12) {
                Text(item.isCrossOver ? "In CrossOver, select the bottle and choose Bottle > Quit All Applications." : "Quit the game and the app “\(item.name)”.")
                Text("M4DX continues by itself as soon as \(item.isCrossOver ? "the bottle" : "the app") is free.").font(.callout).foregroundStyle(.secondary)
            }
            .padding(16).frame(maxWidth: .infinity, alignment: .leading)
            .modifier(Card())
        } footer: {
            Spacer()
            Button("Cancel") { model.cancel() }.keyboardShortcut(.cancelAction)
        }
    }
}
