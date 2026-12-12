import AppKit
import SwiftUI

/// NSWindow 側の最小サイズ設定を補助する。
struct WindowMinSizeModifier: NSViewRepresentable {
    let minWidth: CGFloat
    let minHeight: CGFloat

    func makeNSView(context: Context) -> MinSizeView {
        let view = MinSizeView()
        view.minWidth = minWidth
        view.minHeight = minHeight
        return view
    }

    func updateNSView(_ nsView: MinSizeView, context: Context) {
        nsView.minWidth = minWidth
        nsView.minHeight = minHeight
        nsView.applyMinSize()
    }

    final class MinSizeView: NSView {
        var minWidth: CGFloat = 960
        var minHeight: CGFloat = 640

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            applyMinSize()
        }

        func applyMinSize() {
            guard let window else { return }
            window.minSize = NSSize(width: minWidth, height: minHeight)
        }
    }
}

extension View {
    /// ウィンドウルートのコンテンツにのみ適用し、SwiftUI scene の最小幅をコンテンツ幅として強制する。
    /// 高さを同じ方法で適用すると window chrome 分だけ実効 frame が高くなるため、高さは NSWindow 側へだけ渡す。
    func windowMinSize(width: CGFloat, height: CGFloat) -> some View {
        frame(minWidth: width)
            .background(WindowMinSizeModifier(minWidth: width, minHeight: height))
    }
}
