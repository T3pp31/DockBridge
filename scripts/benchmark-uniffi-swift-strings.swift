import Foundation

// #1664: Isolate Swift conversion work; Data(buffer:) models the synchronous
// copy into RustBuffer. This does not measure a full Rust/Swift call or SFTP.
private enum DecodeError: Error { case bufferOverflow }

private typealias Reader = (data: Data, offset: Int)
private typealias Read = (inout Reader) throws -> String
private typealias Lower = (String) -> Data

private func stringRange(_ reader: inout Reader) throws -> Range<Int> {
    guard reader.data.count - reader.offset >= 4 else { throw DecodeError.bufferOverflow }
    let len = reader.data.withUnsafeBytes {
        Int(Int32(bigEndian: $0.loadUnaligned(fromByteOffset: reader.offset, as: Int32.self)))
    }
    reader.offset += 4
    guard len >= 0, len <= reader.data.count - reader.offset else { throw DecodeError.bufferOverflow }
    return reader.offset..<(reader.offset + len)
}

private func baselineRead(_ reader: inout Reader) throws -> String {
    let range = try stringRange(&reader)
    var value = [UInt8](repeating: 0, count: range.count)
    value.withUnsafeMutableBufferPointer { reader.data.copyBytes(to: $0, from: range) }
    reader.offset = range.upperBound
    return String(decoding: value, as: UTF8.self)
}

private func directRead(_ reader: inout Reader) throws -> String {
    let range = try stringRange(&reader)
    let value = reader.data.withUnsafeBytes { raw in
        String(decoding: raw.bindMemory(to: UInt8.self)[range], as: UTF8.self)
    }
    reader.offset = range.upperBound
    return value
}

private func baselineLower(_ value: String) -> Data {
    value.utf8CString.withUnsafeBufferPointer { pointer in
        pointer.withMemoryRebound(to: UInt8.self) { bytes in
            Data(buffer: UnsafeBufferPointer(rebasing: bytes.dropLast()))
        }
    }
}

private func directLower(_ value: String) -> Data {
    var value = value
    return value.withUTF8 { Data(buffer: $0) }
}

private func encode(_ strings: [[UInt8]]) -> Data {
    var data = Data()
    for bytes in strings {
        var length = Int32(bytes.count).bigEndian
        withUnsafeBytes(of: &length) { data.append(contentsOf: $0) }
        data.append(contentsOf: bytes)
    }
    return data
}

private func verify() throws {
    let strings = ["", "ascii", "\u{feff}先頭", "a\0b", "é/🦀/e\u{301}"]
    let bytes = strings.map { Array($0.utf8) } + [[0xff, 0xc0, 0x80]]
    let data = encode(bytes)
    var baseline: Reader = (data, 0)
    var direct: Reader = (data, 0)
    for expected in bytes {
        let old = try baselineRead(&baseline)
        let new = try directRead(&direct)
        precondition(Array(new.utf8) == Array(old.utf8))
        precondition(Array(new.utf8) == Array(String(decoding: expected, as: UTF8.self).utf8))
        precondition(baseline.offset == direct.offset)
    }
    precondition(direct.offset == data.count)
    for value in strings + [NSString(string: "Foundation/橋/🦀") as String] {
        precondition(directLower(value) == baselineLower(value))
        precondition(directLower(value) == Data(value.utf8))
    }
    for bad in [Data([0, 0, 0]), Data([0, 0, 0, 2, 1]), Data([255, 255, 255, 255])] {
        var reader: Reader = (bad, 0)
        do {
            _ = try directRead(&reader)
            preconditionFailure("accepted invalid length")
        } catch DecodeError.bufferOverflow { }
    }
}

private func elapsed(_ work: () throws -> Int) rethrows -> (Double, Int) {
    let start = DispatchTime.now().uptimeNanoseconds
    let checksum = try work()
    let ms = Double(DispatchTime.now().uptimeNanoseconds - start) / 1_000_000
    return (ms, checksum)
}

private func report(name: String, baseline: () throws -> Int, direct: () throws -> Int) rethrows {
    let expected = try baseline()
    precondition(expected != 0)
    let warmup = try direct()
    precondition(warmup == expected)
    var oldTimes = [Double]()
    var newTimes = [Double]()
    for trial in 0..<9 {
        let old: (Double, Int)
        let new: (Double, Int)
        if trial.isMultiple(of: 2) {
            old = try elapsed(baseline)
            new = try elapsed(direct)
        } else {
            new = try elapsed(direct)
            old = try elapsed(baseline)
        }
        precondition(old.1 == expected && new.1 == expected)
        oldTimes.append(old.0)
        newTimes.append(new.0)
    }
    print("\(name) median: " + String(format: "baseline %.2f ms; direct %.2f ms", oldTimes.sorted()[4], newTimes.sorted()[4]))
}

try verify()
let corpus = (0..<4_096).flatMap { index in
    ["file-\(index)", "/home/test/資料/fixture-\(index).txt", "desktop.example.net", "user\(index % 17)"]
}
let encoded = encode(corpus.map { Array($0.utf8) })

private func decode(_ read: Read) throws -> Int {
    var checksum = 0
    for _ in 0..<30 {
        var reader: Reader = (encoded, 0)
        while reader.offset < encoded.count {
            let string = try read(&reader)
            checksum &+= string.utf8.count + Int(string.utf8.first ?? 0)
        }
    }
    return checksum
}

private func lower(_ convert: Lower) -> Int {
    var checksum = 0
    for _ in 0..<30 {
        for value in corpus {
            let bytes = convert(value)
            checksum &+= bytes.count + Int(bytes.first ?? 0)
        }
    }
    return checksum
}

try report(name: "read", baseline: { try decode(baselineRead) }, direct: { try decode(directRead) })
report(name: "lower", baseline: { lower(baselineLower) }, direct: { lower(directLower) })
