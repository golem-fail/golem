import AuthenticationServices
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

/// Shown in place of the embedded page by "Other Page". Its button's text is
/// reachable only through the DOM: accessibility reads the aria-label.
let otherPageHTML = """
<!doctype html><html><head>
<meta name="viewport" content="width=device-width,initial-scale=1">
<style>
body { font-family: -apple-system, Roboto, sans-serif; margin: 0; padding: 12px; }
button { font-size: 18px; min-width: 44px; min-height: 44px; margin: 4px 0; }
</style></head><body>
<p data-testid="other-status" id="status">other:none</p>
<button data-testid="wv-gamma" aria-label="Gamma button" onclick="set('gamma')">WV Gamma</button>
<script>function set(v) { document.getElementById('status').textContent = 'other:' + v; }</script>
</body></html>
"""

/// The embedded page and the other page, kept alive while either is off
/// screen, as an app does that keeps each tab's WebView between visits.
final class KeptWebViews: ObservableObject {
    let main = makeWebView(html: embeddedPageHTML, url: "https://golem.test/embedded")
    let other = makeWebView(html: otherPageHTML, url: "https://golem.test/other")
}

/// `url` names the page: golem skips a page at `about:blank` as not loaded,
/// which is where `loadHTMLString` without a base URL leaves it.
private func makeWebView(html: String, url: String) -> WKWebView {
    let view = WKWebView()
    if #available(iOS 16.4, *) {
        view.isInspectable = true
    }
    view.loadHTMLString(html, baseURL: URL(string: url))
    return view
}

/// A WebView between a native header and a native bottom bar, the shape of
/// an app whose screens are web pages inside native chrome. "Two WebViews"
/// adds a second, smaller one above it. "Other Page" shows another WebView
/// in its place, and keeps the first one alive off screen.
struct EmbeddedWebViewScreen: View {
    @Environment(\.dismiss) private var dismiss
    @StateObject private var kept = KeptWebViews()
    @State private var two = false
    @State private var other = false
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
            if other {
                KeptView(view: kept.other)
                    .frame(height: 300)
                    .accessibilityIdentifier("other-webview")
            } else {
                KeptView(view: kept.main)
                    .frame(height: 300)
                    .accessibilityIdentifier("embedded-webview")
            }
            HStack {
                Button("Bar Button") { barTapped = "bar" }
                    .accessibilityIdentifier("native-bar-button")
                Spacer()
                Text("bar:\(barTapped)")
                Spacer()
                Button(other ? "Main Page" : "Other Page") { other.toggle() }
                    .accessibilityIdentifier("swap-page")
            }
            .padding(.horizontal)
            .frame(height: 60)
            .background(Color(white: 0.9))
            SignInRow()
            Spacer()
        }
    }
}

private struct PageView: UIViewRepresentable {
    let html: String
    let url: String

    func makeUIView(context: Context) -> WKWebView {
        makeWebView(html: html, url: url)
    }

    func updateUIView(_ view: WKWebView, context: Context) {}
}

/// Shows a WebView that outlives this view.
private struct KeptView: UIViewRepresentable {
    let view: WKWebView

    func makeUIView(context: Context) -> WKWebView {
        view.removeFromSuperview()
        return view
    }

    func updateUIView(_ view: WKWebView, context: Context) {}
}

/// Signs in through a browser sheet (`ASWebAuthenticationSession`) at the URL
/// typed in, and shows the `code` the page hands back on `golemtestb://`.
/// The code a sign-in hands back on `golemtestb://signed-in`: from the
/// browser sheet's callback, or a link the app opens from the browser.
final class SignInResult: ObservableObject {
    static let shared = SignInResult()
    @Published var code = "none"

    func take(_ url: URL) {
        code = URLComponents(url: url, resolvingAgainstBaseURL: false)?
            .queryItems?.first { $0.name == "code" }?.value ?? "cancelled"
    }
}

private struct SignInRow: View {
    @State private var url = ""
    @ObservedObject private var result = SignInResult.shared
    @State private var session: ASWebAuthenticationSession?

    @State private var note = ""

    var body: some View {
        VStack(alignment: .leading) {
            HStack {
                TextField("Sign-in URL", text: $url)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .frame(minHeight: 44)
                Button("Sign in") { start() }
                    .frame(minWidth: 44, minHeight: 44)
            }
            Text("signin:\(result.code)")
            // The keyboard's default autocorrect, which `type` must not let
            // apply (autocorrect.test.toml).
            TextField("Note", text: $note)
                .frame(minHeight: 44)
        }
        .padding()
    }

    private func start() {
        guard let url = URL(string: url) else { return }
        let session = ASWebAuthenticationSession(url: url, callbackURLScheme: "golemtestb") { callback, _ in
            if let callback {
                SignInResult.shared.take(callback)
            } else {
                SignInResult.shared.code = "cancelled"
            }
        }
        session.presentationContextProvider = SignInAnchor.shared
        self.session = session
        session.start()
    }
}

private final class SignInAnchor: NSObject, ASWebAuthenticationPresentationContextProviding {
    static let shared = SignInAnchor()

    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        UIApplication.shared.connectedScenes
            .compactMap { ($0 as? UIWindowScene)?.keyWindow }
            .first ?? ASPresentationAnchor()
    }
}
