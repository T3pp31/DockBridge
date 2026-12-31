# UniFFI Swift string converter benchmark (#1664)

The Swift template in the pinned UniFFI 0.33.0 and on [upstream `main`](https://github.com/mozilla/uniffi-rs/blob/main/uniffi_bindgen/src/bindings/swift/templates/StringHelper.swift) copies strings read from records through a temporary `[UInt8]`. It also materializes `utf8CString` before lowering a top-level string to a Rust buffer. `lift` already decodes borrowed bytes, and `write` already uses the UTF-8 view. Swift binding configuration has no override for the built-in string converter; custom type hooks do not replace it for existing records and functions.

Run the experiment on macOS:

```sh
mkdir -p target
swiftc -O scripts/benchmark-uniffi-swift-strings.swift -o target/benchmark-uniffi-swift-strings
target/benchmark-uniffi-swift-strings
```

One arm64 macOS run with Swift 6.3.3, using the median of nine alternating trials over 491,520 strings per trial:

| Isolated operation | Current approach | Borrowed bytes |
|---|---:|---:|
| Read a length-prefixed string | 1,735 ms | 338 ms |
| Lower a top-level string | 722 ms | 301 ms |

The benchmark uses synthetic filenames, paths, hostnames, and usernames. Both read variants share the same length parser and use the native Swift UTF-8 decoder. The lower variants use a Foundation copy as a stand-in for the synchronous copy into a `RustBuffer`; allocation costs can differ. These are not end-to-end timings and do not establish a speedup for the shipped app or for a particular SFTP operation.

The harness checks empty strings, embedded NUL, a leading BOM, non-ASCII text, malformed UTF-8 replacement, and truncated/negative length rejection by the candidate. A template change should borrow read bytes only for decoding and keep the native decoder (Foundation's NSString-backed decoding can strip a BOM). Lowering can borrow from `String.withUTF8` during the Rust copy, but neither Swift pointer may escape its closure. A real binding change should test round trips through generated converters and benchmark record-heavy responses and string arguments through the actual FFI.

No generated file or generator is changed here. The measured candidates belong in the upstream template so a released fix can be adopted by upgrading UniFFI and regenerating the bindings through `scripts/generate-uniffi.sh`.
