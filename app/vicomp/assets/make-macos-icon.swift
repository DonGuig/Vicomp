// Derives the macOS Dock icon from the full-bleed master art:
//
//     swift make-macos-icon.swift icon-1024.png icon-macos-1024.png
//
// macOS draws a runtime icon (`NSApp.applicationIconImage`, which is what eframe's
// `with_icon` sets) exactly as given — no mask, no inset — so the full-bleed master
// sat in the Dock oversized and square-cornered next to every other app. This bakes
// in Apple's icon grid instead: the art scaled to an 824x824 rounded square, centred
// on the 1024 canvas with a transparent margin. No drop shadow, by choice.
//
// Windows keeps the full-bleed master; its icons aren't expected to carry this inset.

import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let canvas = 1024
let tile = 824.0
// Apple's template corner radius for the 824 tile. A plain circular-arc rounded
// rect rather than Apple's continuous-curvature corner — indistinguishable at Dock
// sizes.
let radius = 185.4

let args = CommandLine.arguments
guard args.count == 3 else {
    FileHandle.standardError.write("usage: make-macos-icon.swift <input.png> <output.png>\n".data(using: .utf8)!)
    exit(2)
}
let input = URL(fileURLWithPath: args[1])
let output = URL(fileURLWithPath: args[2])

guard let source = CGImageSourceCreateWithURL(input as CFURL, nil),
      let art = CGImageSourceCreateImageAtIndex(source, 0, nil)
else {
    FileHandle.standardError.write("cannot read \(input.path)\n".data(using: .utf8)!)
    exit(1)
}

let ctx = CGContext(
    data: nil,
    width: canvas,
    height: canvas,
    bitsPerComponent: 8,
    bytesPerRow: 0,
    space: CGColorSpace(name: CGColorSpace.sRGB)!,
    bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
)!
ctx.interpolationQuality = .high

let inset = (Double(canvas) - tile) / 2
let rect = CGRect(x: inset, y: inset, width: tile, height: tile)
ctx.addPath(CGPath(roundedRect: rect, cornerWidth: radius, cornerHeight: radius, transform: nil))
ctx.clip()
ctx.draw(art, in: rect)

guard let result = ctx.makeImage(),
      let dest = CGImageDestinationCreateWithURL(output as CFURL, UTType.png.identifier as CFString, 1, nil)
else {
    FileHandle.standardError.write("cannot write \(output.path)\n".data(using: .utf8)!)
    exit(1)
}
CGImageDestinationAddImage(dest, result, nil)
guard CGImageDestinationFinalize(dest) else {
    FileHandle.standardError.write("cannot write \(output.path)\n".data(using: .utf8)!)
    exit(1)
}
