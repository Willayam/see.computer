import SwiftUI

struct StatsCell: View {
    @ObservedObject var store: StatsStore
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var from: WordStats?
    @State private var shown: WordStats
    @State private var fraction = 1.0

    init(store: StatsStore) {
        self.store = store
        _shown = State(initialValue: store.shown)
    }

    var body: some View {
        StatsPanel(value: shown, from: from, fraction: fraction)
            .task(id: store.value) {
                guard store.value != shown else { return }
                from = shown
                shown = store.value
                store.shown = store.value
                guard !reduceMotion else { fraction = 1; return }
                fraction = 0
                await Task.yield()
                guard !Task.isCancelled else { return }
                withAnimation(.timingCurve(0.2, 0.8, 0.2, 1, duration: 1.1)) { fraction = 1 }
            }
            .onChange(of: reduceMotion) { _, reduced in
                if reduced { withAnimation(nil) { fraction = 1 } }
            }
    }
}
