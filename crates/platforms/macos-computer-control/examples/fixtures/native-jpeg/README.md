# Independent native JPEG reference

The eight checked-in PNGs are synthetic inputs: black, checkerboard, gradient,
color ramp, alpha, sRGB ICC, Display P3 ICC and Display P3 ICC with alpha.
`Reference.swift` independently applies the recovered display and window encoder
chains at quality 0.75. It also checks the 2.1.347 window zoom path using
a fractional crop and a 0.65 output scale. The generated JPEGs are specific to
the current OS codec. Generate them on the same Mac as the Rust test.

Run these commands from the SDK root.

```sh
SOURCE="$PWD/crates/platforms/macos-computer-control/examples/fixtures/native-jpeg"
OUT="$(mktemp -d "${TMPDIR:-/tmp}/lingxi-native-jpeg.XXXXXX")"
cp "$SOURCE/"*.png "$OUT/"
xcrun swiftc "$SOURCE/Reference.swift" -module-cache-path "$OUT/swift-module-cache" -o "$OUT/reference"
"$OUT/reference" "$OUT"
LINGXI_COMPUTER_JPEG_REFERENCE_DIR="$OUT" CARGO_PROFILE_RELEASE_LTO=false \
  cargo test --release --locked --offline -p platform-macos-computer-control --lib \
  matches_independent_swift_appkit_bytes -- --ignored --nocapture
```

No GUI, input, TCC changes, or screen capture are performed by this encoder
comparison. `MakeProfileFixtures.swift` can regenerate the three ICC inputs into
an explicitly chosen directory. The other five PNGs remain supplied inputs.
The comparison covers synthetic images passed through independent Swift and
Rust implementations. It leaves live window capture and native add-on execution
untested.
