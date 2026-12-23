// Dictation that listens through pauses, using SpeechAnalyzer from macOS 26 and iOS 26.
//
// SFSpeechRecognizer starts over at every pause, without knowing whether the next words
// continue a sentence. This one keeps listening, so its punctuation and capitals are right.

#if compiler(>=6.2) // Older versions of Xcode don't have this API. Change it in build.rs, too.

import AVFoundation
import Network
import Speech

@available(macOS 26.0, iOS 26.0, *)
final class LongDictation {
    private let transcriber: DictationTranscriber
    private let analyzer: SpeechAnalyzer
    private let audio: AsyncStream<AnalyzerInput>.Continuation
    private let converter: AVAudioConverter

    /// Returns nil if the system can't do this in the given language, or not yet.
    init?(locale: Locale, sampleRate: Double) async throws {
        guard let locale = await DictationTranscriber.supportedLocale(equivalentTo: locale) else { return nil }
        transcriber = DictationTranscriber(
            locale: locale, contentHints: [], transcriptionOptions: [.punctuation, .emoji],
            reportingOptions: [.volatileResults], attributeOptions: [])
        if let download = try await AssetInventory.assetInstallationRequest(supporting: [transcriber]) {
            // The language isn't installed yet. Don't make the user wait, but have it ready for another
            // time. It can be half a gigabyte, so only download it if the network isn't a metered one.
            Task {
                for await network in NWPathMonitor()
                where network.status == .satisfied && !network.isExpensive && !network.isConstrained {
                    try? await download.downloadAndInstall()
                    break
                }
            }
            return nil
        }
        guard let mono = AVAudioFormat(standardFormatWithSampleRate: sampleRate, channels: 1),
            let format = await SpeechAnalyzer.bestAvailableAudioFormat(compatibleWith: [transcriber]),
            let converter = AVAudioConverter(from: mono, to: format)
        else { return nil }
        converter.primeMethod = .none
        self.converter = converter
        analyzer = SpeechAnalyzer(modules: [transcriber])
        let input: AsyncStream<AnalyzerInput>
        (input, audio) = AsyncStream.makeStream()
        try await analyzer.start(inputSequence: input)
    }

    /// Calls `report` with everything said so far whenever that changes, until the dictation ends.
    func transcribe(report: @MainActor (String) -> Void) async throws {
        var final = ""
        for try await result in transcriber.results {
            // A result only revises the words since the last final one, which can end anywhere in a sentence.
            let text = final + String(result.text.characters)
            // A final one without audio is only a guess at the punctuation. The next one starts with it if it's right.
            if result.isFinal && !result.range.isEmpty { final = text }
            await report(text)
        }
    }

    func append(_ buffer: AVAudioPCMBuffer) {
        let ratio = converter.outputFormat.sampleRate / converter.inputFormat.sampleRate
        let capacity = AVAudioFrameCount((Double(buffer.frameLength) * ratio).rounded(.up))
        guard let samples = buffer.floatChannelData,
            let mono = AVAudioPCMBuffer(pcmFormat: converter.inputFormat, frameCapacity: buffer.frameLength),
            let mixed = mono.floatChannelData?[0],
            let output = AVAudioPCMBuffer(pcmFormat: converter.outputFormat, frameCapacity: capacity)
        else { return }
        // AVAudioConverter turns more than two channels into silence, so mix them here.
        mono.frameLength = buffer.frameLength
        let channels = Int(buffer.format.channelCount)
        for frame in 0..<Int(buffer.frameLength) {
            var sum: Float = 0
            for channel in 0..<channels { sum += samples[channel][frame * buffer.stride] }
            mixed[frame] = sum / Float(channels)
        }
        var isUsed = false
        converter.convert(to: output, error: nil) { _, status in
            defer { isUsed = true }
            status.pointee = isUsed ? .noDataNow : .haveData
            return isUsed ? nil : mono
        }
        if output.frameLength > 0 { audio.yield(AnalyzerInput(buffer: output)) }
    }

    /// Ends the dictation once it has transcribed all audio so far, or right now if it's cancelled.
    func end(cancel: Bool) {
        audio.finish()
        Task { [analyzer] in
            if cancel {
                await analyzer.cancelAndFinishNow()
            } else {
                try? await analyzer.finalizeAndFinishThroughEndOfInput()
            }
        }
    }
}

#endif
