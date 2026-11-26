/// vt-decode — hardware H.264 decode for beam's camera feed, bridged to Rust over pipes.
///
/// beam (Rust) receives the phone's SRT stream, demuxes MPEG-TS and spawns this helper:
///   • stdin  (Rust → us): `[u32 LE len][Annex-B access unit]`, one per video frame.
///   • stdout (us → Rust): `[u32 LE w][u32 LE h][w*h*4 bytes BGRA]`, one per decoded frame,
///     scaled by VideoToolbox so the short side is at most `MAX_SHORT` (env, default 720).
///   • stderr: text status lines.
/// SPS/PPS come in-band (HaishinKit repeats them on every keyframe); a change rebuilds the
/// session. Frames before the first SPS/PPS are dropped.
///
/// Build: swiftc -O -framework VideoToolbox -framework CoreMedia -framework CoreVideo \
///          -framework Foundation beam/swift/vt-decode.swift -o vt-decode

import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

func note(_ s: String) {
    FileHandle.standardError.write(Data((s + "\n").utf8))
}

let maxShort = Int(ProcessInfo.processInfo.environment["MAX_SHORT"] ?? "") ?? 720
let out = FileHandle.standardOutput

/// Split Annex-B (00 00 01 / 00 00 00 01 start codes) into NAL units.
func nalUnits(_ d: [UInt8]) -> [ArraySlice<UInt8>] {
    var starts: [(pos: Int, len: Int)] = []
    var i = 0
    while i + 2 < d.count {
        if d[i] == 0, d[i + 1] == 0 {
            if d[i + 2] == 1 { starts.append((i, 3)); i += 3; continue }
            if i + 3 < d.count, d[i + 2] == 0, d[i + 3] == 1 { starts.append((i, 4)); i += 4; continue }
        }
        i += 1
    }
    var nals: [ArraySlice<UInt8>] = []
    for (k, s) in starts.enumerated() {
        let begin = s.pos + s.len
        var end = k + 1 < starts.count ? starts[k + 1].pos : d.count
        while end > begin, d[end - 1] == 0 { end -= 1 } // trailing zero bytes
        if end > begin { nals.append(d[begin..<end]) }
    }
    return nals
}

final class Decoder {
    private var sps: [UInt8] = []
    private var pps: [UInt8] = []
    private var format: CMVideoFormatDescription?
    private var session: VTDecompressionSession?
    private var packed: [UInt8] = []

    func decode(_ au: [UInt8]) {
        var slices: [ArraySlice<UInt8>] = []
        var newSPS = sps, newPPS = pps
        for nal in nalUnits(au) {
            switch nal[nal.startIndex] & 0x1F {
            case 7: newSPS = Array(nal)
            case 8: newPPS = Array(nal)
            case 1, 5: slices.append(nal)
            default: break // AUD, SEI, filler
            }
        }
        if newSPS != sps || newPPS != pps || session == nil, !newSPS.isEmpty, !newPPS.isEmpty {
            sps = newSPS; pps = newPPS
            makeSession()
        }
        guard let session, let format, !slices.isEmpty else { return }
        // AVCC: each NAL prefixed with its 4-byte big-endian length.
        var avcc: [UInt8] = []
        for s in slices {
            let n = UInt32(s.count).bigEndian
            withUnsafeBytes(of: n) { avcc.append(contentsOf: $0) }
            avcc.append(contentsOf: s)
        }
        var block: CMBlockBuffer?
        guard CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault, memoryBlock: nil, blockLength: avcc.count,
            blockAllocator: kCFAllocatorDefault, customBlockSource: nil, offsetToData: 0,
            dataLength: avcc.count, flags: 0, blockBufferOut: &block) == noErr, let block else { return }
        _ = avcc.withUnsafeBytes {
            CMBlockBufferReplaceDataBytes(with: $0.baseAddress!, blockBuffer: block,
                                          offsetIntoDestination: 0, dataLength: avcc.count)
        }
        var sample: CMSampleBuffer?
        var size = avcc.count
        guard CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault, dataBuffer: block, formatDescription: format,
            sampleCount: 1, sampleTimingEntryCount: 0, sampleTimingArray: nil,
            sampleSizeEntryCount: 1, sampleSizeArray: &size, sampleBufferOut: &sample) == noErr,
              let sample else { return }
        // Synchronous decode: the output handler runs before this returns.
        let st = VTDecompressionSessionDecodeFrame(session, sampleBuffer: sample, flags: [],
                                                   infoFlagsOut: nil) { [weak self] status, _, image, _, _ in
            guard status == noErr, let image else { return }
            self?.emit(image)
        }
        if st != noErr { note("decode error \(st)") }
    }

    private func makeSession() {
        if let s = session { VTDecompressionSessionInvalidate(s); session = nil }
        format = nil
        var fmt: CMVideoFormatDescription?
        let st = sps.withUnsafeBufferPointer { s in
            pps.withUnsafeBufferPointer { p in
                let ptrs = [s.baseAddress!, p.baseAddress!]
                let sizes = [sps.count, pps.count]
                return CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    allocator: kCFAllocatorDefault, parameterSetCount: 2, parameterSetPointers: ptrs,
                    parameterSetSizes: sizes, nalUnitHeaderLength: 4, formatDescriptionOut: &fmt)
            }
        }
        guard st == noErr, let fmt else { note("bad SPS/PPS \(st)"); return }
        let dims = CMVideoFormatDescriptionGetDimensions(fmt)
        let (w, h) = (Int(dims.width), Int(dims.height))
        let scale = min(1.0, Double(maxShort) / Double(min(w, h)))
        let ow = Int(Double(w) * scale) & ~1, oh = Int(Double(h) * scale) & ~1
        let attrs: [CFString: Any] = [
            kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA,
            kCVPixelBufferWidthKey: ow, kCVPixelBufferHeightKey: oh,
        ]
        var s: VTDecompressionSession?
        let cs = VTDecompressionSessionCreate(
            allocator: kCFAllocatorDefault, formatDescription: fmt, decoderSpecification: nil,
            imageBufferAttributes: attrs as CFDictionary, outputCallback: nil, decompressionSessionOut: &s)
        guard cs == noErr, let s else { note("session error \(cs)"); return }
        VTSessionSetProperty(s, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        session = s; format = fmt
        note("session \(w)x\(h) → \(ow)x\(oh)")
    }

    private func emit(_ pb: CVPixelBuffer) {
        CVPixelBufferLockBaseAddress(pb, .readOnly)
        defer { CVPixelBufferUnlockBaseAddress(pb, .readOnly) }
        guard let base = CVPixelBufferGetBaseAddress(pb) else { return }
        let w = CVPixelBufferGetWidth(pb), h = CVPixelBufferGetHeight(pb)
        let stride = CVPixelBufferGetBytesPerRow(pb), row = w * 4
        let total = 8 + row * h
        if packed.count != total { packed = [UInt8](repeating: 0, count: total) }
        packed.withUnsafeMutableBytes { dst in
            dst.storeBytes(of: UInt32(w).littleEndian, toByteOffset: 0, as: UInt32.self)
            dst.storeBytes(of: UInt32(h).littleEndian, toByteOffset: 4, as: UInt32.self)
            for y in 0..<h {
                memcpy(dst.baseAddress! + 8 + y * row, base + y * stride, row)
            }
        }
        out.write(Data(packed))
    }
}

/// Read exactly `n` bytes from stdin, or nil at EOF.
func readExactly(_ n: Int) -> [UInt8]? {
    var buf = [UInt8](repeating: 0, count: n)
    var got = 0
    while got < n {
        let r = buf.withUnsafeMutableBytes { read(0, $0.baseAddress! + got, n - got) }
        if r <= 0 { return nil }
        got += r
    }
    return buf
}

let decoder = Decoder()
note("ready")
while let hdr = readExactly(4) {
    let len = Int(UInt32(hdr[0]) | UInt32(hdr[1]) << 8 | UInt32(hdr[2]) << 16 | UInt32(hdr[3]) << 24)
    guard len > 0, len < 16_000_000, let au = readExactly(len) else { break }
    decoder.decode(au)
}
note("eof")
