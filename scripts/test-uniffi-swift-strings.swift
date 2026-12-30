// #1664: This fixture is appended to the generated source by the shell driver.
private func requireBytes(_ actual: String, _ expected: [UInt8]) {
    precondition(actual.utf8.elementsEqual(expected))
}

private func verifyStrings(checkNegativeLength: Bool) throws {
    let strings = ["", "a\0b", "\u{feff}先頭", "e\u{301}/🦀", NSString(string: "Foundation/橋") as String,
                   String(repeating: "é/橋/🦀\0", count: 1024)]
    for value in strings {
        let expected = Array(value.utf8)
        let lower = FfiConverterString.lower(value)
        precondition(lower.len == expected.count)
        precondition(UnsafeBufferPointer(start: lower.data, count: expected.count).elementsEqual(expected))
        requireBytes(try FfiConverterString.lift(lower), expected)

        let record = KbdInteractivePromptRecord(text: value, echo: false)
        let lifted = try FfiConverterTypeKbdInteractivePromptRecord.lift(
            FfiConverterTypeKbdInteractivePromptRecord.lower(record)
        )
        requireBytes(lifted.text, expected)
        precondition(!lifted.echo)
    }

    let buffer: RustBuffer = {
        var temporary = String(repeating: "owned/🦀\0", count: 1000)
        let lower = FfiConverterString.lower(temporary)
        temporary.replaceSubrange(temporary.startIndex..., with: "replacement")
        return lower
    }()
    requireBytes(try FfiConverterString.lift(buffer), Array(String(repeating: "owned/🦀\0", count: 1000).utf8))

    let invalid: [UInt8] = [0xff, 0xc0, 0x80]
    let repaired = Array(String(decoding: invalid, as: UTF8.self).utf8)
    requireBytes(try FfiConverterString.lift(RustBuffer(bytes: invalid)), repaired)
    let malformedPrompt = RustBuffer(bytes: [0, 0, 0, 3] + invalid + [1])
    let prompt = try FfiConverterTypeKbdInteractivePromptRecord.lift(malformedPrompt)
    requireBytes(prompt.text, repaired)
    precondition(prompt.echo)

    let fullData = Data([9, 9, 0, 0, 0, 2, 0x61, 0, 9, 9, 9, 9])
    var slicedReader = (data: fullData[2...], offset: 2)
    requireBytes(try FfiConverterString.read(from: &slicedReader), [0x61, 0])
    precondition(slicedReader.offset == 8)

    var badLengths: [([UInt8], Int)] = [([0, 0, 0], 0), ([0, 0, 0, 2, 0], 4), ([127, 255, 255, 255], 4)]
    if checkNegativeLength { badLengths.append(([255, 255, 255, 255], 4)) }
    for (bytes, expectedOffset) in badLengths {
        var reader = (data: Data(bytes), offset: 0)
        do {
            _ = try FfiConverterString.read(from: &reader)
            preconditionFailure("accepted malformed length \(bytes)")
        } catch UniffiInternalError.bufferOverflow {
            precondition(reader.offset == expectedOffset)
        }
        do {
            _ = try FfiConverterTypeKbdInteractivePromptRecord.lift(RustBuffer(bytes: bytes))
            preconditionFailure("accepted malformed record \(bytes)")
        } catch UniffiInternalError.bufferOverflow { }
    }
}

private func benchmarkStrings() throws {
    let corpus = (0..<8192).map { index in
        "file-\(index)-\(index.isMultiple(of: 2) ? "/資料/🦀" : "ascii")"
    }
    typealias PromptConverter = FfiConverterTypeKbdInteractivePromptRecord
    var records = createWriter()
    for value in corpus { PromptConverter.write(.init(text: value, echo: true), into: &records) }
    func measure(_ name: String, _ work: () throws -> Int) rethrows {
        let expected = try work()
        precondition(expected > 0)
        var times: [Double] = []
        for _ in 0..<7 {
            let start = DispatchTime.now().uptimeNanoseconds
            let result = try work()
            precondition(result == expected)
            times.append(Double(DispatchTime.now().uptimeNanoseconds - start) / 1_000_000)
        }
        print("\(name): \(times.sorted()[3]) ms median; checksum \(expected)")
    }
    try measure("record read from RustBuffer") {
        var sum = 0
        for _ in 0..<30 {
            let allocation = RustBuffer(bytes: records)
            defer { allocation.deallocate() }
            var reader = createReader(data: Data(rustBuffer: allocation))
            for _ in corpus {
                sum += try PromptConverter.read(from: &reader).text.utf8.count
            }
        }
        return sum
    }
    measure("string lower and free RustBuffer") {
        var sum = 0
        for _ in 0..<30 {
            for value in corpus {
                let lower = FfiConverterString.lower(value)
                sum += Int(lower.len)
                lower.deallocate()
            }
        }
        return sum
    }
}

try verifyStrings(checkNegativeLength: !CommandLine.arguments.contains("--baseline"))
print("Generated Swift/Rust string buffer checks passed")
if CommandLine.arguments.contains("--benchmark") { try benchmarkStrings() }
