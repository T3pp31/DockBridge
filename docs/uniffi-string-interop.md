# Swift UniFFI string conversion (#1664)

`scripts/generate-uniffi.sh` applies a checked backport to the pinned UniFFI Swift
output. Nested reads decode UTF-8 directly from the serialized buffer. Top-level
string lowering borrows Swift's UTF-8 for the duration of the call that copies
it into a Rust-owned `RustBuffer`. The ABI and serialized formats are unchanged.

On macOS, build and regenerate, then run the same interoperability test used in CI:

```bash
scripts/generate-uniffi.sh "" debug
bash scripts/test-uniffi-swift-strings.sh
```

To compare the two implementations with the same Rust library, run the optional
microbenchmark against the old and new generated sources:

```bash
generated=apps/macos/DockBridge/Generated/DockBridgeUniffi.swift
git show 4a2ad9c7:"$generated" > /tmp/DockBridgeUniffi.baseline.swift
bash scripts/test-uniffi-swift-strings.sh "" /tmp/DockBridgeUniffi.baseline.swift --baseline --benchmark
bash scripts/test-uniffi-swift-strings.sh "" "$generated" --benchmark
```

On Apple M5 with macOS 26.5.1, Swift 6.3.3 (`-O`) and the debug Rust static
library, the median of seven measured iterations (245,760 strings each) was:

| Operation | Original | Backport |
| --- | ---: | ---: |
| Decode generated records from Rust-backed storage | 120.17 ms | 91.36 ms |
| Lower strings to Rust-owned buffers and free them | 30.75 ms | 24.50 ms |

Each path produced the same UTF-8 byte-count checksum before and after the change
(`4513260`). This measures the converter and buffer operations, not SFTP transfer
latency or app performance.
