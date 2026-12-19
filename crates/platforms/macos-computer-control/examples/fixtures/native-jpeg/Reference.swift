import AppKit
import ImageIO
import CryptoKit
import Foundation

// Independent reconstruction from the observed native encoder call sequences.
// The synthetic PNG input boundary excludes live ScreenCaptureKit capture.
guard CommandLine.arguments.count == 2 else { fatalError("supply the synthetic PNG directory") }
let root = URL(fileURLWithPath: CommandLine.arguments[1], isDirectory: true)
var cases: [[String: Any]] = []
func sha(_ bytes: Data) -> String { SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined() }

// 2.1.347 appScopedZoomWindowMethod (arm64 continuation at 0x657f0).
// All fixtures fit the unscaled model budget. Use a fractional subregion
// of each backing image and a second independent scale for the output.
func windowZoom(_ image: CGImage) -> Data {
    let w = CGFloat(image.width), h = CGFloat(image.height)
    let extent = CGRect(x: 0, y: 0, width: w, height: h)
    let requested = CGRect(x: w / 4, y: h / 8, width: min(w * 7 / 16, 512), height: min(h / 2, 512))
    let crop = requested.intersection(extent).integral.intersection(extent)
    let width = max(1, Int((crop.width * 0.65).rounded()))
    let height = max(1, Int((crop.height * 0.65).rounded()))
    guard let source = image.cropping(to: crop),
          let context = CGContext(data: nil, width: width, height: height,
                                  bitsPerComponent: 8, bytesPerRow: 0,
                                  space: source.colorSpace ?? CGColorSpaceCreateDeviceRGB(),
                                  bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
    else { fatalError("window zoom crop or context failed") }
    context.interpolationQuality = .high
    context.draw(source, in: CGRect(x: 0, y: 0, width: width, height: height))
    guard let rendered = context.makeImage(),
          let bytes = NSBitmapImageRep(cgImage: rendered).representation(
              using: .jpeg, properties: [.compressionFactor: 0.75])
    else { fatalError("window zoom JPEG failed") }
    return bytes
}

for url in try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: nil).filter({ $0.pathExtension == "png" }).sorted(by: { $0.path < $1.path }) {
    try autoreleasepool {
        let png = try Data(contentsOf: url)
        guard let source = CGImageSourceCreateWithData(png as CFData, nil),
              let cgImage = CGImageSourceCreateImageAtIndex(source, 0, nil) else { fatalError("fixture PNG decode failed") }
        let image = NSImage(cgImage: cgImage, size: NSSize(width: cgImage.width, height: cgImage.height))
        guard let tiff = image.tiffRepresentation,
              let bitmap = NSBitmapImageRep(data: tiff),
              let jpeg = bitmap.representation(using: .jpeg, properties: [.compressionFactor: 0.75]) else { fatalError("AppKit reference encoding failed") }
        try jpeg.write(to: url.deletingPathExtension().appendingPathExtension("jpg"))
        let directBitmap = NSBitmapImageRep(cgImage: cgImage)
        guard let windowJPEG = directBitmap.representation(using: .jpeg, properties: [.compressionFactor: 0.75]) else { fatalError("window bitmap reference") }
        try windowJPEG.write(to: url.deletingPathExtension().appendingPathExtension("bitmap.jpg"))
        let zoom = windowZoom(cgImage)
        try zoom.write(to: url.deletingPathExtension().appendingPathExtension("zoom.jpg"))
        cases.append(["name": url.lastPathComponent, "width": cgImage.width, "height": cgImage.height,
                      "zoomJpegSha256": sha(zoom), "zoomJpegBytes": zoom.count,
                      "pngSha256": sha(png), "jpegSha256": sha(jpeg), "jpegBytes": jpeg.count, "windowJpegSha256": sha(windowJPEG), "windowJpegBytes":windowJPEG.count])
    }
}
let receipt: [String: Any] = ["referenceVersion": "2.1.325", "windowZoomReferenceVersion": "2.1.347", "macOS": ProcessInfo.processInfo.operatingSystemVersionString,
    "quality": 0.75, "pipeline": ["ImageIO PNG decode", "NSImage(cgImage:size actual pixel dimensions)", "TIFFRepresentation", "NSBitmapImageRep(data:)", "JPEG compressionFactor 0.75"],
    "cases": cases, "limits": ["Independent same-host AppKit pipeline reconstruction; not execution of the proprietary native continuation", "PNG boundary excludes ScreenCaptureKit capture/resize/color-space equivalence"]]
try JSONSerialization.data(withJSONObject: receipt, options: [.prettyPrinted, .sortedKeys]).write(to: root.appendingPathComponent("reference.json"))
print("Encoded \(cases.count) independent AppKit fixtures")
