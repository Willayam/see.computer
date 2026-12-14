#if DEBUG
    import AVFoundation
    import UIKit

    /// `ios/scripts/bench-phone.sh` launches the app with `-seeBench`. It
    /// transcribes `Documents/bench.wav` every few seconds and appends one JSON
    /// line per run to `Documents/bench.jsonl`, naming whether the app was in
    /// front, so the same run measures both once something else is opened.
    /// Silence playback keeps the app alive in the background without needing
    /// the microphone permission.
    final class Bench {
        private let player = AVAudioPlayerNode()
        private let audio = AVAudioEngine()
        private var samples: [Float] = []
        private var startedAt = Date()
        private var runs = 0
        private let limit = 40
        private var log: URL {
            Paths.documents.appendingPathComponent(Self.cloudRequested ? "cloud-bench.jsonl" : "bench.jsonl")
        }

        private var replayTake: UInt64 = 0
        private var replayJob: UInt64 = 0
        private var replayStarted = DispatchTime.now()
        private var replayFinished = DispatchTime.now()
        private var replayResult: [String: Any]?
        private var replayReport: Engine.CloudReport?
        private var replayWinner: ComparisonLog.Delivered?
        private var replayComparison: (source: Engine.Source, comparison: Engine.Comparison)?

        private static var cloudOff: Bool { CommandLine.arguments.contains("-seeCloudBenchOff") }
        private static var cloudRequested: Bool {
            cloudOff || CommandLine.arguments.contains("-seeCloudBench")
        }
        static var isRequested: Bool { cloudRequested || CommandLine.arguments.contains("-seeBench") }

        func start() {
            samples = WavFile.samples16k(Paths.documents.appendingPathComponent("bench.wav")) ?? []
            try? FileManager.default.removeItem(at: log)
            if Self.cloudRequested {
                startCloudReplay()
                return
            }
            write(["event": "launch", "samples": samples.count, "footprint_mb": footprint()])
            keepAlive()
            let engineStarted = Date()
            Engine.shared.onStage = { [weak self] stage in
                guard let self else { return }
                switch stage {
                case .ready:
                    self.write([
                        "event": "ready", "load_ms": ms(since: engineStarted),
                        "footprint_mb": self.footprint(), "peak_mb": self.peak(),
                    ])
                    self.run()
                case .failed(let message):
                    self.write(["event": "failed", "message": message])
                default:
                    break
                }
            }
            Engine.shared.onDone = { [weak self] _, result, _ in
                guard let self else { return }
                var line: [String: Any] = [
                    "event": "run", "n": self.runs, "wall_ms": ms(since: self.startedAt),
                    "state": Bench.stateName, "footprint_mb": self.footprint(),
                    "audio_ms": self.samples.count / 16,
                ]
                switch result {
                case .success(let text): line["text"] = text
                case .failure(let failure): line["error"] = failure.message
                }
                self.write(line)
                self.runs += 1
                guard self.runs < self.limit else { return }
                DispatchQueue.main.asyncAfter(deadline: .now() + 2) { self.run() }
            }
            Engine.shared.start(previews: false)
        }

        private func startCloudReplay() {
            let prefix = "-seeCloudBenchID="
            let id = CommandLine.arguments.first { $0.hasPrefix(prefix) }
            write([
                "event": "launch", "samples": samples.count,
                "id": id.map { String($0.dropFirst(prefix.count)) } ?? "",
            ])
            guard !samples.isEmpty else {
                write(["event": "missing-audio"])
                return
            }
            keepAlive()
            let engine = Engine.shared
            engine.onStage = { [weak self] stage in
                switch stage {
                case .ready: self?.replay()
                case .failed: self?.write(["event": "engine-failed"])
                default: break
                }
            }
            engine.onCloudReport = { [weak self] take, report in
                guard let self, take == self.replayTake else { return }
                self.replayReport = report
                self.recordReplay()
            }
            engine.onDone = { [weak self] job, result, source in
                guard let self, job == self.replayJob else { return }
                let elapsed = DispatchTime.now().uptimeNanoseconds - self.replayFinished.uptimeNanoseconds
                let text = try? result.get()
                let words = text?.split(whereSeparator: \.isWhitespace).count
                let ms = Int(elapsed / 1_000_000)
                if let text, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    self.replayWinner = .init(job: job, time: Date(), seconds: Double(self.samples.count) / 16_000,
                                              source: source, text: text)
                }
                self.replayResult = [
                    "event": "run", "n": self.runs + 1,
                    "engine": words == nil ? "failure" : source.rawValue,
                    "finish_ms": ms, "words": words ?? 0,
                    "foreground": UIApplication.shared.applicationState == .active,
                ]
                self.recordReplay()
            }
            engine.onCompare = { [weak self] job, source, comparison in
                guard let self, !Self.cloudOff, job == self.replayJob else { return }
                self.replayComparison = (source, comparison)
                if let winner = self.replayWinner, winner.source != source {
                    ComparisonLog.write(winner, other: comparison)
                }
                self.recordReplay()
            }
            engine.start(previews: true)
            let key = CloudKey.load()
            engine.setCloud(enabled: !Self.cloudOff, key: key)
            if Self.cloudOff || key == nil { ComparisonLog.erase() }
        }

        private func replay() {
            replayResult = nil
            replayReport = nil
            replayWinner = nil
            replayComparison = nil
            Engine.shared.warm()
            replayTake = Engine.shared.begin()
            replayStarted = .now()
            feedReplay(from: 0)
        }

        private func feedReplay(from offset: Int) {
            let end = min(offset + 683, samples.count)
            let deadline = replayStarted + .nanoseconds(end * 1_000_000_000 / 16_000)
            DispatchQueue.main.asyncAfter(deadline: deadline) { [self] in
                Engine.shared.feed(Array(samples[offset..<end]))
                if end < samples.count {
                    feedReplay(from: end)
                } else {
                    // The app waits 150 ms for the last microphone block, and the microphone keeps delivering.
                    for block in 1...3 {
                        DispatchQueue.main.asyncAfter(deadline: .now() + 0.043 * Double(block)) {
                            Engine.shared.feed([Float](repeating: 0, count: 683))
                        }
                    }
                    DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) { [self] in
                        replayFinished = .now()
                        replayJob = Engine.shared.finish()
                    }
                }
            }
        }

        private func recordReplay(waitForComparison: Bool = true) {
            guard var line = replayResult, let report = replayReport else { return }
            if waitForComparison, report.outcome == "text", replayComparison == nil {
                let job = replayJob
                // The local engine can fail to return text after a cloud win.
                DispatchQueue.main.asyncAfter(deadline: .now() + 3) { [self] in
                    guard job == replayJob else { return }
                    recordReplay(waitForComparison: false)
                }
                return
            }
            replayResult = nil
            line["loser_engine"] = replayComparison.map { $0.source.rawValue as Any } ?? NSNull()
            line["loser_ms"] = replayComparison.map { $0.comparison.ms as Any } ?? NSNull()
            line["winner_ms"] = replayComparison.map { $0.comparison.deliveredMs as Any } ?? NSNull()
            line["outcome"] = report.outcome
            line["open_ms"] = report.openMS.map { $0 as Any } ?? NSNull()
            line["ready_ms"] = report.readyMS.map { $0 as Any } ?? NSNull()
            line["reply_ms"] = report.replyMS.map { $0 as Any } ?? NSNull()
            write(line)
            runs += 1
            let once = Self.cloudOff || CommandLine.arguments.contains("-seeCloudBenchOnce")
            guard !once, runs < 5 else { return }
            DispatchQueue.main.asyncAfter(deadline: .now() + 2) { self.replay() }
        }

        private func run() {
            startedAt = Date()
            Engine.shared.begin()
            Engine.shared.feed(samples)
            _ = Engine.shared.finish()
        }

        private func keepAlive() {
            let session = AVAudioSession.sharedInstance()
            try? session.setCategory(.playback, options: [.mixWithOthers])
            try? session.setActive(true)
            audio.attach(player)
            let format = audio.outputNode.inputFormat(forBus: 0)
            audio.connect(player, to: audio.mainMixerNode, format: format)
            guard let silence = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: 4800) else { return }
            silence.frameLength = 4800
            try? audio.start()
            player.scheduleBuffer(silence, at: nil, options: .loops)
            player.play()
        }

        private static var stateName: String {
            switch UIApplication.shared.applicationState {
            case .active: return "foreground"
            case .inactive: return "inactive"
            case .background: return "background"
            @unknown default: return "unknown"
            }
        }

        private func footprint() -> Int {
            vmInfo().map { Int($0.phys_footprint / 1_048_576) } ?? -1
        }

        /// The highest footprint so far, so the model's first-run rewrite shows up.
        private func peak() -> Int {
            vmInfo().map { Int($0.ledger_phys_footprint_peak / 1_048_576) } ?? -1
        }

        private func vmInfo() -> task_vm_info_data_t? {
            var info = task_vm_info_data_t()
            var count = mach_msg_type_number_t(
                MemoryLayout<task_vm_info_data_t>.size / MemoryLayout<natural_t>.size)
            let status = withUnsafeMutablePointer(to: &info) { pointer in
                pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                    task_info(mach_task_self_, task_flavor_t(TASK_VM_INFO), $0, &count)
                }
            }
            return status == KERN_SUCCESS ? info : nil
        }

        private func write(_ line: [String: Any]) {
            guard var data = try? JSONSerialization.data(withJSONObject: line) else { return }
            data.append(0x0A)
            if let handle = try? FileHandle(forWritingTo: log) {
                handle.seekToEndOfFile()
                handle.write(data)
                try? handle.close()
            } else {
                try? data.write(to: log)
            }
        }
    }

    private func ms(since date: Date) -> Int {
        Int(Date().timeIntervalSince(date) * 1000)
    }
#endif
