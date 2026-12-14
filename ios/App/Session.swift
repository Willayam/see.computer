import AVFoundation
import UIKit

/// How long the microphone stays armed after the last take.
enum ReadyFor: String, CaseIterable, Identifiable {
    case fiveMinutes, fifteenMinutes, oneHour, untilOff

    var id: String { rawValue }

    var seconds: TimeInterval? {
        switch self {
        case .fiveMinutes: return 5 * 60
        case .fifteenMinutes: return 15 * 60
        case .oneHour: return 60 * 60
        case .untilOff: return nil
        }
    }

    var label: String {
        switch self {
        case .fiveMinutes: return "5 minutes"
        case .fifteenMinutes: return "15 minutes"
        case .oneHour: return "1 hour"
        case .untilOff: return "Until I turn it off"
        }
    }
}

/// The one owner of the microphone, the engine and `state.json`. The keyboard
/// reads that file and sends signals. It never decides anything here.
@MainActor
final class Session: ObservableObject {
    let stats = StatsStore()
    @Published private(set) var state = SessionState()
    @Published private(set) var stage: Engine.Stage = .waiting
    @Published private(set) var recent: [History.Entry] = History.recent(limit: recentLimit)
    @Published private(set) var cloudEnabled = false
    @Published private(set) var hasCloudKey = false
    /// The app was opened by the keyboard and could not send the user back.
    @Published var showSwipeBack = false
    @Published var readyFor: ReadyFor {
        didSet {
            UserDefaults.standard.set(readyFor.rawValue, forKey: "readyFor")
            scheduleDisarm()
        }
    }

    private let microphone = Microphone()
    private let engine = Engine.shared
    private var micIsOn = false
    /// The take being recorded, as the engine numbers it.
    private var live: LiveTake?
    private var job: UInt64 = 0
    /// The short wait for the last audio block. Cancel can still stop it.
    private var pendingFinish: DispatchWorkItem?
    private var disarmAt: DispatchWorkItem?
    /// iOS can suspend the app once a call takes the microphone, mid-transcription.
    private var takeTask = UIBackgroundTaskIdentifier.invalid
    private var lastPing = Date.distantPast
    private var keyboardWatch: Timer?
    /// The user is in another app, so the keyboard's silence does not end the take.
    private var keyboardAway = false
    private var stateNeedsWrite = false
    /// The user sent the live words, so the finished take must not be typed again.
    private var takeSent = false
    /// Tells a tap from this app's own field apart from one that launched or resumed it.
    private var hasBeenInFront = false
    private var takeStarted = Date()
    private var spokenSeconds: Double = 0
    private var takeAudio = CaptureStats()
    private var finishAsked = Date()
    private var comparesTake = false
    private var comparisonWinner: ComparisonLog.Delivered?

    /// A keyboard that stops pinging has gone: the user left, or it was killed. A host also closes
    /// it when the user scrolls, so the wait is long enough to read and tap the field again.
    private static let keyboardGoneAfter: TimeInterval = 30
    /// A take the user walked away from ends after this, in case they forgot it.
    private static let awayLimit: TimeInterval = 5 * 60
    private static let recentLimit = 30
    private static let cloudEnabledKey = "cloudTranscription"

    init(benching: Bool) {
        readyFor =
            UserDefaults.standard.string(forKey: "readyFor").flatMap(ReadyFor.init(rawValue:))
            ?? .oneHour
        var restored = SessionState()
        // Takes the keyboard has not placed yet outlive the app being killed.
        restored.takes = Bridge.read(SessionState.self, "state.json")?.takes ?? []
        restored.model = stage.model
        state = restored
        publish()
        guard !benching else { return }
        stats.refresh()
        Diagnostics.log("app_launch", ["phase": state.phase.rawValue])
        Island.endLeftovers()

        engine.onStage = { [weak self] stage in
            MainActor.assumeIsolated { self?.stageChanged(stage) }
        }
        engine.onDone = { [weak self] job, result, source in
            MainActor.assumeIsolated { self?.finished(job: job, result, source: source) }
        }
        engine.onCompare = { [weak self] job, source, comparison in
            MainActor.assumeIsolated { self?.compared(job: job, source: source, comparison) }
        }
        engine.onPreview = { [weak self] utterance, words in
            MainActor.assumeIsolated { self?.previewed(words, from: utterance) }
        }
        engine.onCloudReport = { utterance, report in
            Diagnostics.log("cloud_report", [
                "take": utterance, "outcome": report.outcome,
                "open_ms": report.openMS.map { String($0) } ?? "",
                "ready_ms": report.readyMS.map { String($0) } ?? "",
                "reply_ms": report.replyMS.map { String($0) } ?? "",
            ])
        }
        engine.start(previews: true)
        applyCloudSettings(enabled: UserDefaults.standard.bool(forKey: Self.cloudEnabledKey))

        Signals.observe(.ping) { [weak self] in
            Signals.post(.pong)
            MainActor.assumeIsolated {
                self?.lastPing = Date()
                if self?.stateNeedsWrite == true { self?.sendState() }
            }
        }
        Signals.observe(.start) { [weak self] in
            MainActor.assumeIsolated {
                guard let start = Bridge.read(DictationStart.self, "start.json") else { return }
                Bridge.remove("start.json")
                self?.startTake(start)
            }
        }
        Signals.observe(.stop) { [weak self] in MainActor.assumeIsolated { self?.stopTake() } }
        Signals.observe(.cancel) { [weak self] in MainActor.assumeIsolated { self?.cancelTake() } }
        Signals.observe(.away) { [weak self] in MainActor.assumeIsolated { self?.keyboardLeft(away: true) } }
        Signals.observe(.closed) { [weak self] in MainActor.assumeIsolated { self?.keyboardLeft(away: false) } }
        Signals.observe(.sent) { [weak self] in MainActor.assumeIsolated { self?.fieldSent() } }

        let center = NotificationCenter.default
        center.addObserver(forName: .finishFromIsland, object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.stopTake(by: "island") }
        }
        center.addObserver(forName: .turnOffFromIsland, object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.turnOff() }
        }
        center.addObserver(
            forName: UIApplication.didBecomeActiveNotification, object: nil, queue: .main
        ) { [weak self] _ in
            Diagnostics.log("app_active")
            MainActor.assumeIsolated { self?.hasBeenInFront = true }
        }
        center.addObserver(
            forName: UIApplication.willResignActiveNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.hasBeenInFront = false }
        }
        center.addObserver(
            forName: UIApplication.didEnterBackgroundNotification, object: nil, queue: .main
        ) { [weak self] _ in
            Diagnostics.log("app_background")
            MainActor.assumeIsolated { self?.showSwipeBack = false }
        }
        center.addObserver(
            forName: AVAudioSession.interruptionNotification,
            object: AVAudioSession.sharedInstance(), queue: .main
        ) { [weak self] note in
            let raw = note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt
            let began = raw.flatMap(AVAudioSession.InterruptionType.init(rawValue:)) == .began
            let reason = note.userInfo?[AVAudioSessionInterruptionReasonKey] as? UInt
            MainActor.assumeIsolated {
                Diagnostics.log(
                    "interruption",
                    [
                        "type": began ? "began" : "ended", "reason": reason.map(String.init) ?? "none",
                        "phase": self?.state.phase.rawValue ?? "none",
                    ])
                if began { self?.micLost(because: "interruption") }
            }
        }
        center.addObserver(
            forName: .AVAudioEngineConfigurationChange, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.routeChanged() }
        }
        center.addObserver(
            forName: AVAudioSession.mediaServicesWereResetNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                Diagnostics.log("media_services_reset")
                self?.micLost(because: "media_reset")
                self?.microphone.rebuild()
            }
        }
    }

    // MARK: Arming. iOS only lets the microphone start while the app is in front.

    /// Idempotent, because every path into the app calls it.
    func arm() async {
        guard !micIsOn else { return }
        guard await AVAudioApplication.requestRecordPermission() else {
            Diagnostics.log("arm_denied")
            state.problem = "Microphone access is off."
            publish()
            return
        }
        do {
            try microphone.start()
        } catch {
            Diagnostics.log("arm_failed", ["error": error])
            state.problem = "The microphone would not start."
            publish()
            return
        }
        micIsOn = true
        Diagnostics.log("armed", ["phase": state.phase.rawValue])
        state.problem = nil
        if state.phase == .off { state.phase = .armed }
        publish()
        scheduleDisarm()
    }

    /// Drops a take still being recorded. One already being written finishes, so
    /// its words are not lost.
    func turnOff() {
        disarmAt?.cancel()
        Diagnostics.log("mic_off", ["phase": state.phase.rawValue])
        if state.phase == .recording {
            Diagnostics.log("take_dropped", ["seconds": Date().timeIntervalSince(takeStarted)])
            stopWatchingKeyboard()
            microphone.endCapture()
            engine.discard()
            state.phase = .off
        }
        microphone.stop()
        micIsOn = false
        if state.phase != .transcribing {
            state.phase = .off
            state.problem = nil
        }
        publish()
    }

    func retryEngine() {
        guard case .failed = stage else { return }
        Diagnostics.log("engine_retry")
        stageChanged(.waiting)
        comparisonWinner = nil
        engine.restart(previews: true)
        applyCloudSettings(enabled: cloudEnabled)
    }

    func setCloudEnabled(_ enabled: Bool) {
        applyCloudSettings(enabled: enabled)
    }

    func saveCloudKey(_ key: String) -> Bool {
        guard CloudKey.save(key) else { return false }
        applyCloudSettings(enabled: cloudEnabled)
        return true
    }

    func removeCloudKey() -> Bool {
        guard CloudKey.remove() else { return false }
        applyCloudSettings(enabled: false)
        return true
    }

    private func applyCloudSettings(enabled: Bool) {
        let key = CloudKey.load()
        hasCloudKey = key != nil
        cloudEnabled = enabled && hasCloudKey
        UserDefaults.standard.set(cloudEnabled, forKey: Self.cloudEnabledKey)
        engine.setCloud(enabled: cloudEnabled, key: cloudEnabled ? key : nil)
        if !cloudEnabled {
            comparesTake = false
            comparisonWinner = nil
            ComparisonLog.erase()
        }
    }

    /// A keyboard tap brought the app forward. Arm, then go straight back, unless
    /// the model still has to download or the tap came from this app's own field.
    func openedFromKeyboard() {
        let wasInFront = UIApplication.shared.applicationState == .active && hasBeenInFront
        Task {
            await arm()
            Diagnostics.log("opened_from_keyboard", ["in_front": wasInFront, "phase": state.phase.rawValue])
            guard micIsOn, Engine.isModelPrepared else {
                Diagnostics.log("handoff_not_ready", ["mic": micIsOn, "model": Engine.isModelPrepared])
                return
            }
            let handoff = Bridge.read(Handoff.self, "handoff.json")
            if wasInFront, let start = handoff?.start {
                // A model still loading leaves the handoff for the keyboard, which starts once it is ready.
                guard case .ready = stage else {
                    Diagnostics.log("handoff_waits_for_model", ["stage": stage])
                    return
                }
                Diagnostics.log("handoff_in_front")
                Bridge.remove("handoff.json")
                startTake(start)
                return
            }
            let host = handoff?.host
            if let host, HostReturn.open(bundle: host) {
                Diagnostics.log("host_return", ["host": host])
                return
            }
            Diagnostics.log("swipe_back", ["host": host ?? "none"])
            showSwipeBack = true
        }
    }

    private func scheduleDisarm() {
        disarmAt?.cancel()
        guard state.phase == .armed, let seconds = readyFor.seconds else { return }
        let work = DispatchWorkItem { [weak self] in
            Diagnostics.log("disarm_timer")
            self?.turnOff()
        }
        disarmAt = work
        DispatchQueue.main.asyncAfter(deadline: .now() + seconds, execute: work)
    }

    // MARK: Takes

    private func startTake(_ start: DictationStart) {
        guard state.phase == .armed else {
            Diagnostics.log("start_ignored", ["phase": state.phase.rawValue])
            return
        }
        guard Date().timeIntervalSince(start.asked) < Bridge.handoffWindow else { return }
        switch stage {
        case .ready:
            break
        case .failed(let message):
            Diagnostics.log("start_refused", ["error": message])
            state.problem = message
            publish()
            return
        case .waiting, .loading, .downloading:
            // The worker reads no audio until the model has loaded. A take begun now would
            // record unheard and finish long after the user tapped Done.
            Diagnostics.log("start_refused", ["stage": stage])
            publish()
            return
        }
        disarmAt?.cancel()
        Bridge.remove("words.json")
        keyboardAway = false
        takeSent = false
        // iOS can reclaim the memory-mapped weights while the app sits idle. As on
        // the Mac, page them back in during the take rather than after it.
        engine.warm()
        let utterance = engine.begin()
        guard utterance != 0 else {
            settle(problem: "The speech engine stopped.")
            return
        }
        comparesTake = cloudEnabled
        live = LiveTake(start: start, utterance: utterance)
        let engine = self.engine
        let audio = CaptureStats()
        takeAudio = audio
        takeStarted = Date()
        Diagnostics.log("take_started", ["stage": stage])
        microphone.beginCapture {
            audio.add($0)
            engine.feed($0)
        }
        state.phase = .recording
        state.problem = nil
        state.since = takeStarted
        state.start = start
        publish()
        watchKeyboard()
    }

    /// The take so far, for the keyboard to show. A late pass changes nothing once
    /// the take has ended, and one the engine began for an earlier take is dropped.
    private func previewed(_ words: String, from utterance: UInt64) {
        guard state.phase == .recording else { return }
        guard let preview = live?.preview(words, from: utterance) else {
            Diagnostics.log("preview_stale", ["utterance": utterance, "current": live?.utterance ?? 0])
            return
        }
        Bridge.write(preview, "words.json")
        Signals.post(.words)
    }

    /// A closed keyboard that is not back within `keyboardGoneAfter` ends the take.
    private func keyboardLeft(away: Bool) {
        guard state.phase == .recording else { return }
        Diagnostics.log(away ? "keyboard_away" : "keyboard_closed")
        keyboardAway = away
    }

    private func fieldSent() {
        Diagnostics.log("field_sent", ["phase": state.phase.rawValue])
        switch state.phase {
        case .recording:
            takeSent = true
            stopTake(by: "sent")
        case .transcribing:
            takeSent = true
        default:
            break
        }
    }

    private func stopTake(by cause: String = "keyboard") {
        guard state.phase == .recording else {
            Diagnostics.log("stop_ignored", ["phase": state.phase.rawValue, "by": cause])
            return
        }
        let seconds = Date().timeIntervalSince(takeStarted)
        spokenSeconds = seconds
        stopWatchingKeyboard()
        state.phase = .transcribing
        publish()
        takeTask = UIApplication.shared.beginBackgroundTask { [weak self] in
            MainActor.assumeIsolated {
                Diagnostics.log("background_expired", ["phase": self?.state.phase.rawValue ?? "none"])
                self?.endTakeTask()
            }
        }
        // The tap delivers audio in blocks, so the last word is still in one.
        let work = DispatchWorkItem { [self] in
            pendingFinish = nil
            microphone.endCapture()
            let audio = takeAudio.summary()
            Diagnostics.log(
                "take_stopped",
                [
                    "by": cause, "seconds": seconds, "audio_s": audio.seconds,
                    "peak_db": audio.peak, "rms_db": audio.rms,
                ])
            finishAsked = Date()
            job = engine.finish()
            if job == 0 {
                Diagnostics.log("engine_finish_failed")
                settle(problem: "The speech engine stopped.")
            }
        }
        pendingFinish = work
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15, execute: work)
    }

    private func cancelTake() {
        Diagnostics.log("take_cancelled", ["phase": state.phase.rawValue])
        switch state.phase {
        case .recording:
            stopWatchingKeyboard()
            microphone.endCapture()
            engine.discard()
        case .transcribing:
            if let pending = pendingFinish {
                pending.cancel()
                pendingFinish = nil
                microphone.endCapture()
                engine.discard()
            }
            // A transcript still in flight now matches no job and lands nowhere.
            job = 0
        default:
            return
        }
        settle(problem: nil)
    }

    private func finished(
        job finishedJob: UInt64, _ result: Result<String, EngineFailure>, source: Engine.Source
    ) {
        guard finishedJob == job else {
            Diagnostics.log("transcript_stale", ["job": finishedJob, "current": job])
            return
        }
        job = 0
        comparisonWinner = nil
        let engineMs = Int(Date().timeIntervalSince(finishAsked) * 1000)
        switch result {
        case .success(let text):
            let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
            if trimmed.isEmpty {
                let audio = takeAudio.summary()
                Diagnostics.log(
                    "transcript_empty",
                    ["engine_ms": engineMs, "audio_s": audio.seconds, "peak_db": audio.peak, "rms_db": audio.rms])
                settle(problem: nil)
                return
            }
            Diagnostics.log(
                "transcript_delivered",
                [
                    "words": trimmed.split(whereSeparator: \.isWhitespace).count,
                    "chars": trimmed.count, "engine_ms": engineMs, "engine": source.rawValue,
                ])
            let now = Date()
            let take = Take(
                id: Int64(now.timeIntervalSince1970 * 1000), text: trimmed, finished: now,
                sent: takeSent ? true : nil, start: state.start)
            state.keep(take, at: now)
            // The day file first, so words the keyboard cannot place are already in History.
            let saved = History.append(trimmed, at: now)
            settle(problem: saved ? nil : "Couldn’t save to History. Copy your words from Recent.")
            // The keyboard has the take by now. Recent gains this one entry, and the day
            // files are read again only by the statistics, off the main thread.
            recent = Array(([History.Entry(at: now, text: trimmed)] + recent).prefix(Self.recentLimit))
            StatsStore.logTake(at: now, seconds: spokenSeconds, text: trimmed)
            stats.refresh()
            if comparesTake {
                comparisonWinner = .init(job: finishedJob, time: now, seconds: spokenSeconds,
                                         source: source, text: text)
            }
        case .failure(let failure):
            Diagnostics.log("engine_error", ["error": failure.message, "engine_ms": engineMs])
            settle(problem: failure.message)
        }
    }

    private func compared(job: UInt64, source: Engine.Source, _ comparison: Engine.Comparison) {
        guard cloudEnabled, let winner = comparisonWinner, winner.job == job,
              winner.source != source else { return }
        comparisonWinner = nil
        ComparisonLog.write(winner, other: comparison)
        Diagnostics.log("transcript_compare", [
            "engine": source.rawValue, "engine_ms": comparison.ms,
            "words": comparison.text.split(whereSeparator: \.isWhitespace).count,
            "equal": winner.text == comparison.text,
        ])
    }

    /// Every way a take can end comes through here, so none can leave the state
    /// saying the mic is ready when it is not.
    private func settle(problem: String?) {
        endTakeTask()
        state.phase = micIsOn ? .armed : .off
        state.problem = problem
        publish()
        scheduleDisarm()
    }

    private func endTakeTask() {
        guard takeTask != .invalid else { return }
        UIApplication.shared.endBackgroundTask(takeTask)
        takeTask = .invalid
    }

    /// Nothing else ends a tapped take if the keyboard process dies or is
    /// suspended, and the microphone would keep recording what comes next.
    private func watchKeyboard() {
        lastPing = Date()
        keyboardWatch = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                let limit = self.keyboardAway ? Self.awayLimit : Self.keyboardGoneAfter
                guard Date().timeIntervalSince(self.lastPing) > limit else { return }
                Diagnostics.log(
                    "keyboard_gone", ["since_ping_s": Date().timeIntervalSince(self.lastPing), "away": self.keyboardAway])
                self.stopTake(by: "keyboard_gone")
            }
        }
    }

    private func stopWatchingKeyboard() {
        keyboardWatch?.invalidate()
        keyboardWatch = nil
    }

    // MARK: The system taking the microphone away, or the engine failing

    /// Says nothing, because the next tap brings the mic back.
    private func micLost(because cause: String) {
        Diagnostics.log("mic_lost", ["by": cause, "mic": micIsOn, "phase": state.phase.rawValue])
        guard micIsOn else { return }
        if state.phase == .recording { stopTake(by: "mic_lost") }
        turnOff()
    }

    private func routeChanged() {
        Diagnostics.log("route_change", ["mic": micIsOn, "phase": state.phase.rawValue])
        guard micIsOn else { return }
        do {
            try microphone.restart()
        } catch {
            Diagnostics.log("route_restart_failed", ["error": error])
            micLost(because: "route")
        }
    }

    private func stageChanged(_ newStage: Engine.Stage) {
        switch (stage, newStage) {
        case (.downloading, .downloading), (_, .failed): break
        default: Diagnostics.log("engine_stage", ["stage": newStage])
        }
        stage = newStage
        if state.model != newStage.model {
            state.model = newStage.model
            publish()
        }
        guard case .failed(let message) = newStage else { return }
        Diagnostics.log("engine_failed", ["error": message, "phase": state.phase.rawValue])
        switch state.phase {
        case .recording:
            stopWatchingKeyboard()
            microphone.endCapture()
        case .transcribing:
            pendingFinish?.cancel()
            pendingFinish = nil
            microphone.endCapture()
            job = 0
        default:
            return
        }
        settle(problem: message)
    }

    private func publish() {
        sendState()
        Island.show(state)
    }

    private func sendState() {
        state.dropExpired(at: Date())
        stateNeedsWrite = !Bridge.write(state, "state.json")
        if !stateNeedsWrite { Signals.post(.changed) }
    }
}

private extension Engine.Stage {
    var model: SessionState.Model {
        switch self {
        case .waiting, .loading: return .loading
        case .downloading: return .downloading
        case .ready: return .ready
        case .failed: return .failed
        }
    }
}
