import SwiftUI
import UIKit
import UniformTypeIdentifiers

struct SettingsView: View {
    @EnvironmentObject private var session: Session
    @Environment(\.dismiss) private var dismiss
    @State private var tryIt = ""
    @State private var pickingFolder = false
    @State private var termCount = 0
    @State private var connected = DictionaryFolder.isConnected
    @State private var cloudKey = ""
    @State private var cloudKeyProblem: String?
    @AppStorage(TypingLanguages.key, store: TypingLanguages.store) private var typingLanguages = TypingLanguages.device
    @AppStorage(TypingLog.key, store: TypingLog.store) private var keepsTypingLog = true

    private var hasNoDictations: Bool { session.recent.isEmpty }

    var body: some View {
        NavigationStack {
            Form {
                if hasNoDictations {
                    Section {
                        Button("Add the keyboard and allow Full Access") {
                            UIApplication.shared.open(URL(string: UIApplication.openSettingsURLString)!)
                        }
                        TextField("Then try it here.", text: $tryIt, axis: .vertical)
                            .lineLimit(2...6)
                    } header: {
                        Text("Set up the keyboard")
                    } footer: {
                        Text("In Settings, open Keyboards, turn on see.computer, then turn on Allow Full Access. The keyboard needs it to talk to this app. With Cloud transcription off, your audio and text stay on this iPhone.")
                    }
                }

                Section {
                    Picker("Keep the mic ready for", selection: $session.readyFor) {
                        ForEach(ReadyFor.allCases) { Text($0.label).tag($0) }
                    }
                }

                Section {
                    Toggle("Use cloud transcription", isOn: Binding(
                        get: { session.cloudEnabled }, set: { session.setCloudEnabled($0) }
                    ))
                    .disabled(!session.hasCloudKey)
                    SecureField(session.hasCloudKey ? "New AssemblyAI key" : "AssemblyAI key", text: $cloudKey)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    Button(session.hasCloudKey ? "Replace key" : "Save key") {
                        cloudKeyProblem = session.saveCloudKey(cloudKey) ? nil : "Couldn’t save the key."
                        if cloudKeyProblem == nil { cloudKey = "" }
                    }
                    .disabled(cloudKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    if session.hasCloudKey {
                        Button("Remove key", role: .destructive) {
                            cloudKeyProblem = session.removeCloudKey() ? nil : "Couldn’t remove the key."
                            cloudKey = ""
                        }
                    }
                    if let cloudKeyProblem {
                        Text(cloudKeyProblem).foregroundStyle(.secondary)
                    }
                } header: {
                    Text("Cloud transcription")
                } footer: {
                    Text("When this is on, the app sends each take’s audio to AssemblyAI’s EU service while you talk. The speech engine on your iPhone still runs and supplies the words if the cloud is slow or offline. Your iPhone keeps both results for comparison when both engines return text, and erases the comparisons when you turn this off.")
                }

                Section {
                    if connected {
                        LabeledContent("Words", value: termCount.formatted())
                        Button("Disconnect the dictionary folder", role: .destructive) {
                            DictionaryFolder.disconnect()
                            connected = false
                            session.stats.refresh()
                        }
                    } else {
                        Button("Use the dictionary from your Mac") { pickingFolder = true }
                    }
                } header: {
                    Text("Dictionary")
                } footer: {
                    if !connected { Text("Choose iCloud Drive, Documents, see.computer.") }
                }

                Section {
                    Picker("Languages", selection: $typingLanguages) {
                        ForEach(TypingLanguages.allCases) { Text($0.label).tag($0) }
                    }
                    .onChange(of: typingLanguages) { _, _ in Signals.post(.typingLanguagesChanged) }
                    Toggle("Keep a typing log", isOn: $keepsTypingLog)
                        .onChange(of: keepsTypingLog) { _, on in if !on { TypingLog.erase() } }
                } header: {
                    Text("Keyboard")
                } footer: {
                    Text("The typing log keeps each key, swipe and correction on this iPhone so mistyped words can be studied later. Turning it off deletes it. Swipe typing uses FUTO Swipe.")
                }
            }
            .navigationTitle("Settings")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) { doneButton }
            }
        }
        .fileImporter(isPresented: $pickingFolder, allowedContentTypes: [.folder]) { result in
            guard case .success(let url) = result else { return }
            DictionaryFolder.connect(url)
            connected = true
            countTerms(syncing: true)
            session.stats.refresh()
        }
        .task { countTerms(syncing: false) }
    }

    @ViewBuilder private var doneButton: some View {
        if #available(iOS 26, *) {
            Button(role: .close) { dismiss() }
        } else {
            Button("Done") { dismiss() }.fontWeight(.semibold)
        }
    }

    private func countTerms(syncing: Bool) {
        DispatchQueue.global(qos: .utility).async {
            if syncing { DictionaryFolder.sync() }
            let count = DictionaryFolder.termCount()
            DispatchQueue.main.async { termCount = count }
        }
    }
}
