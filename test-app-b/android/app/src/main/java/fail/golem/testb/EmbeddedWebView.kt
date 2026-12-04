package fail.golem.testb

import android.annotation.SuppressLint
import android.webkit.WebView
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.material3.Button
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView

/// The same page as the iOS EmbeddedWebView.swift. "WV Under Bar" sits just
/// past the WebView's bottom edge, under the native bar: in the page, not on
/// screen.
private const val EMBEDDED_PAGE = """<!doctype html><html><head>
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
</body></html>"""

private const val SECOND_PAGE = """<!doctype html><html><head>
<meta name="viewport" content="width=device-width,initial-scale=1">
</head><body style="font-family: -apple-system, Roboto, sans-serif; margin: 0; padding: 8px;">
<p data-testid="wv2-title">WV Second</p>
</body></html>"""

/// A WebView between a native header and a native bottom bar, the shape of
/// an app whose screens are web pages inside native chrome. "Two WebViews"
/// adds a second, smaller one above it.
@Composable
fun EmbeddedWebViewScreen(onClose: () -> Unit) {
    var two by remember { mutableStateOf(false) }
    var barTapped by remember { mutableStateOf("none") }
    Column(modifier = Modifier.fillMaxSize()) {
        Row(
            modifier = Modifier.fillMaxWidth().height(56.dp).padding(horizontal = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Button(onClick = onClose) { Text("Close WebView") }
            Text("Native Header")
            Button(onClick = { two = !two }) { Text(if (two) "One WebView" else "Two WebViews") }
        }
        if (two) {
            PageView(SECOND_PAGE, "https://golem.test/second", Modifier.fillMaxWidth().height(100.dp).semantics {
                contentDescription = "second-webview"
            })
        }
        PageView(EMBEDDED_PAGE, "https://golem.test/embedded", Modifier.fillMaxWidth().height(300.dp).semantics {
            contentDescription = "embedded-webview"
        })
        Row(
            modifier = Modifier.fillMaxWidth().height(60.dp).background(Color(0xFFE6E6E6))
                .padding(horizontal = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Button(onClick = { barTapped = "bar" }) { Text("Bar Button") }
            Text("bar:$barTapped")
        }
    }
}

/// `url` names the page: golem skips a page at `about:blank` as not loaded.
@SuppressLint("SetJavaScriptEnabled")
@Composable
private fun PageView(html: String, url: String, modifier: Modifier) {
    AndroidView(
        modifier = modifier,
        factory = { context ->
            WebView.setWebContentsDebuggingEnabled(true)
            WebView(context).apply {
                settings.javaScriptEnabled = true
                loadDataWithBaseURL(url, html, "text/html", "utf-8", null)
            }
        },
    )
}
