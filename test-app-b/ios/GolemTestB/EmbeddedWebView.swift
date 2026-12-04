import SwiftUI
import WebKit

/// The page both platforms load into the embedded WebView (Android has the
/// same markup in EmbeddedWebView.kt). "WV Under Bar" sits just past the
/// WebView's bottom edge, under the native bar: in the page, not on screen.
let embeddedPageHTML = """
<!doctype html><html><head>
<meta name="viewport" content="width=device-width,initial-scale=1">
<style>
body { font-family: -apple-system, Roboto, sans-serif; margin: 0; padding: 12px; }
button { font-size: 18px; min-width: 44px; min-height: 44px; margin: 4px 0; }
#under { position: absolute; top: 340px; }
</style></head><body>
<p data-testid="wv-status" id="status">wv:none</p>
<button data-testid="wv-alpha" onclick="set('alpha')">WV Alpha</button>
<button data-testid="wv-beta" aria-label="Beta button" onclick="set('beta')">WV Beta</button>
<button data-testid="wv-under" id="under" onclick="set('under')">WV Under Bar</button>
<div style="height: 1200px"></div>
<script>function set(v) { document.getElementById('status').textContent = 'wv:' + v; }</script>
</body></html>
"""

let secondPageHTML = """
<!doctype html><html><head>
<meta name="viewport" content="width=device-width,initial-scale=1">
</head><body style="font-family: -apple-system, Roboto, sans-serif; margin: 0; padding: 8px;">
<p data-testid="wv2-title">WV Second</p>
</body></html>
"""

/// A WebView between a native header and a native bottom bar, the shape of
/// an app whose screens are web pages inside native chrome. "Two WebViews"
/// adds a second, smaller one above it.
struct EmbeddedWebViewScreen: View {
    @Environment(\.dismiss) private var dismiss
    @State private var two = false
    @State private var barTapped = "none"

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Button("Close WebView") { dismiss() }
                    .accessibilityIdentifier("close-webview")
                Spacer()
                Text("Native Header").font(.headline)
                Spacer()
                Button(two ? "One WebView" : "Two WebViews") { two.toggle() }
                    .accessibilityIdentifier("toggle-second-webview")
            }
            .padding(.horizontal)
            .frame(height: 56)
            if two {
                PageView(html: secondPageHTML, url: "https://golem.test/second")
                    .frame(height: 100)
                    .accessibilityIdentifier("second-webview")
            }
            PageView(html: embeddedPageHTML, url: "https://golem.test/embedded")
                .frame(height: 300)
                .accessibilityIdentifier("embedded-webview")
            HStack {
                Button("Bar Button") { barTapped = "bar" }
                    .accessibilityIdentifier("native-bar-button")
                Spacer()
                Text("bar:\(barTapped)")
            }
            .padding(.horizontal)
            .frame(height: 60)
            .background(Color(white: 0.9))
            Spacer()
        }
    }
}

/// `url` names the page: golem skips a page at `about:blank` as not loaded,
/// which is where `loadHTMLString` without a base URL leaves it.
private struct PageView: UIViewRepresentable {
    let html: String
    let url: String

    func makeUIView(context: Context) -> WKWebView {
        let view = WKWebView()
        if #available(iOS 16.4, *) {
            view.isInspectable = true
        }
        view.loadHTMLString(html, baseURL: URL(string: url))
        return view
    }

    func updateUIView(_ view: WKWebView, context: Context) {}
}
