package fail.golem.testb

import android.annotation.SuppressLint
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.view.ViewGroup
import android.webkit.WebView
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Button
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.KeyboardType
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

/// The same page as otherPageHTML in the iOS EmbeddedWebView.swift.
private const val OTHER_PAGE = """<!doctype html><html><head>
<meta name="viewport" content="width=device-width,initial-scale=1">
<style>
body { font-family: -apple-system, Roboto, sans-serif; margin: 0; padding: 12px; }
button { font-size: 18px; min-width: 44px; min-height: 44px; margin: 4px 0; }
</style></head><body>
<p data-testid="other-status" id="status">other:none</p>
<button data-testid="wv-gamma" aria-label="Gamma button" onclick="set('gamma')">WV Gamma</button>
<script>function set(v) { document.getElementById('status').textContent = 'other:' + v; }</script>
</body></html>"""

/// A WebView between a native header and a native bottom bar, the shape of
/// an app whose screens are web pages inside native chrome. "Two WebViews"
/// adds a second, smaller one above it. "Other Page" shows another WebView
/// in its place, and keeps the first one alive off screen.
@Composable
fun EmbeddedWebViewScreen(onClose: () -> Unit) {
    var two by remember { mutableStateOf(false) }
    var other by remember { mutableStateOf(false) }
    var barTapped by remember { mutableStateOf("none") }
    val context = LocalContext.current
    val main = remember { makeWebView(context, EMBEDDED_PAGE, "https://golem.test/embedded") }
    val otherView = remember { makeWebView(context, OTHER_PAGE, "https://golem.test/other") }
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
        if (other) {
            KeptView(otherView, Modifier.fillMaxWidth().height(300.dp).semantics {
                contentDescription = "other-webview"
            })
        } else {
            KeptView(main, Modifier.fillMaxWidth().height(300.dp).semantics {
                contentDescription = "embedded-webview"
            })
        }
        Row(
            modifier = Modifier.fillMaxWidth().height(60.dp).background(Color(0xFFE6E6E6))
                .padding(horizontal = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.SpaceBetween,
        ) {
            Button(onClick = { barTapped = "bar" }) { Text("Bar Button") }
            Text("bar:$barTapped")
            Button(onClick = { other = !other }) { Text(if (other) "Main Page" else "Other Page") }
        }
        var signInUrl by remember { mutableStateOf("") }
        Row(
            modifier = Modifier.fillMaxWidth().padding(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            OutlinedTextField(
                value = signInUrl,
                onValueChange = { signInUrl = it },
                label = { Text("Sign-in URL") },
                singleLine = true,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri, autoCorrect = false),
                modifier = Modifier.weight(1f),
            )
            Button(onClick = { openSignIn(context, signInUrl) }) { Text("Sign in") }
        }
        Text("signin:${SignIn.result}", modifier = Modifier.padding(horizontal = 8.dp))
        // The keyboard's default autocorrect, which `type` must not let apply
        // (autocorrect.test.toml).
        var note by remember { mutableStateOf("") }
        OutlinedTextField(
            value = note,
            onValueChange = { note = it },
            label = { Text("Note") },
            singleLine = true,
            modifier = Modifier.fillMaxWidth().padding(8.dp),
        )
    }
}

/// The code the sign-in page hands back on `golemtestb://signed-in`.
object SignIn {
    var result by mutableStateOf("none")
}

/// Signs in through a Custom Tab at `url`. The extra makes it a Custom Tab
/// without the androidx.browser library.
private fun openSignIn(context: Context, url: String) {
    // The emulator reaches the host's loopback at 10.0.2.2.
    val uri = Uri.parse(url.replace("://127.0.0.1", "://10.0.2.2"))
    val extras = Bundle().apply { putBinder("android.support.customtabs.extra.SESSION", null) }
    runCatching { context.startActivity(Intent(Intent.ACTION_VIEW, uri).putExtras(extras)) }
}

/// `url` names the page: golem skips a page at `about:blank` as not loaded.
@SuppressLint("SetJavaScriptEnabled")
private fun makeWebView(context: Context, html: String, url: String): WebView {
    WebView.setWebContentsDebuggingEnabled(true)
    return WebView(context).apply {
        settings.javaScriptEnabled = true
        loadDataWithBaseURL(url, html, "text/html", "utf-8", null)
    }
}

@Composable
private fun PageView(html: String, url: String, modifier: Modifier) {
    AndroidView(modifier = modifier, factory = { context -> makeWebView(context, html, url) })
}

/// Shows a WebView that outlives this composable.
@Composable
private fun KeptView(view: WebView, modifier: Modifier) {
    AndroidView(
        modifier = modifier,
        factory = {
            (view.parent as? ViewGroup)?.removeView(view)
            view
        },
    )
}
