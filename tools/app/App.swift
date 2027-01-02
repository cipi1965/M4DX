// SPDX-License-Identifier: LGPL-3.0-or-later
import SwiftUI

@main struct M4DXApp: App {
    @State private var model = Model(payload: Bundle.main.resourceURL!.appending(path: "M4DX"))

    var body: some Scene {
        Window("M4DX", id: "main") { RootView(model: model).task { await model.start() } }
            .windowResizability(.contentSize)
    }
}
