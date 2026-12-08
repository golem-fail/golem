package fail.golem.testb

import android.Manifest
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.provider.MediaStore
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.zIndex
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTag
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import kotlinx.coroutines.flow.MutableStateFlow

// The fixture image is tiny (7×11); real photos are large. Match the fixture
// by picking the first image within this bound on both axes rather than
// hardcoding 7×11 in the app (the e2e asserts the exact size).
private const val SMALL_MAX = 64

/// Process-lifetime notification store updated by the broadcast
/// receiver below. TestScreen observes it for the
/// `notification-display-b` element that push_notification.test
/// asserts against.
object NotificationStore {
    val latestBody = MutableStateFlow("")
}

class MainActivity : ComponentActivity() {
    /// Receives the broadcast that `golem-driver` sends via
    /// `adb shell am broadcast -a fail.golem.testb.PUSH_NOTIFICATION
    /// --es body "..."`. Pulls the body extra into the store; the
    /// Compose UI re-renders. Mirrors test-app-b's iOS path where
    /// UNUserNotificationCenterDelegate updates `NotificationStore`.
    private val receiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            val body = intent?.getStringExtra("body") ?: ""
            NotificationStore.latestBody.value = body
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // RECEIVER_EXPORTED is required for `adb shell am broadcast`
        // to reach us on Android 13+ — the adb process is external to
        // the app, so an internal-only receiver would silently drop
        // the broadcast. The intent action is namespaced under the
        // bundle id so other apps' receivers don't intercept it.
        ContextCompat.registerReceiver(
            this,
            receiver,
            IntentFilter("fail.golem.testb.PUSH_NOTIFICATION"),
            ContextCompat.RECEIVER_EXPORTED,
        )
        setContent {
            MaterialTheme {
                Surface(modifier = Modifier.fillMaxSize()) {
                    var showWebView by remember { mutableStateOf(false) }
                    if (showWebView) {
                        EmbeddedWebViewScreen(onClose = { showWebView = false })
                    } else {
                        // An overlay, so the screen's layout (which other
                        // flows rely on) doesn't move.
                        Box {
                            TestScreen()
                            Button(
                                onClick = { showWebView = true },
                                modifier = Modifier.align(Alignment.TopEnd).padding(8.dp),
                            ) { Text("Web") }
                        }
                    }
                }
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        intent.data?.takeIf { it.scheme == "golemtestb" }?.let {
            SignIn.result = it.getQueryParameter("code") ?: "none"
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        unregisterReceiver(receiver)
    }
}

@Composable
fun TestScreen() {
    var counter by remember { mutableStateOf(0) }
    var status by remember { mutableStateOf("Ready") }
    var toggleOn by remember { mutableStateOf(false) }
    var occTapped by remember { mutableStateOf("none") }
    var galleryDims by remember { mutableStateOf("pending") }
    var camera by remember { mutableStateOf("pending") }
    var notify by remember { mutableStateOf("pending") }
    var choice by remember { mutableStateOf("none") }
    var choosing by remember { mutableStateOf(false) }
    val requestCamera = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { granted -> camera = if (granted) "granted" else "denied" }
    val requestNotify = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { granted -> notify = if (granted) "granted" else "denied" }
    val notification by NotificationStore.latestBody.collectAsState()
    val context = LocalContext.current

    Column(
        modifier = Modifier
            .fillMaxSize()
            .padding(24.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(16.dp)
    ) {
        Text(
            "GOLEM Test B",
            fontSize = 28.sp,
            modifier = Modifier.semantics { contentDescription = "app-b-title" }
        )

        // Native occlusion routing fixture. An opaque overlay (drawn on top via
        // zIndex, clickable so it catches taps) covers the left + centre of the
        // button, leaving the right edge clear. A naive centre tap lands on the
        // overlay ("occ:overlay"); the occlusion-aware tap must route to the
        // clear right edge and fire the button ("occ:button"). Near the top so
        // it's on-screen at launch.
        Text("occ:$occTapped", fontSize = 16.sp)
        Box {
            Button(
                onClick = { occTapped = "button" },
                modifier = Modifier
                    .width(240.dp)
                    .height(80.dp)
                    .semantics { contentDescription = "occ-button" }
            ) {
                Text("OCC Native")
            }
            Box(
                modifier = Modifier
                    .align(Alignment.Center)
                    .width(80.dp)
                    .height(80.dp)
                    .zIndex(1f)
                    .background(Color(0xCCCC0000))
                    .clickable { occTapped = "overlay" }
                    .semantics { contentDescription = "occ-overlay" }
            )
        }

        // Updated by the BroadcastReceiver above on every
        // push_notification broadcast. push_notification.test asserts
        // the body text shows up here.
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            Text("Notification:")
            Text(
                notification,
                modifier = Modifier.semantics {
                    contentDescription = "notification-display-b"
                }
            )
        }

        Text(
            status,
            modifier = Modifier.semantics { contentDescription = "status-label" }
        )

        Text(
            "Shared Data",
            modifier = Modifier.semantics { contentDescription = "shared-data-display" }
        )

        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            Button(
                onClick = { status = "Refreshed" },
                modifier = Modifier.semantics { contentDescription = "refresh-button" }
            ) {
                Text("Refresh")
            }
            Button(onClick = { choosing = true }) { Text("Choose") }
            Text("Choice: $choice", fontSize = 12.sp)
        }

        // A Compose dialog carries no resource ids, so the alert e2e
        // answers it by label.
        if (choosing) {
            AlertDialog(
                onDismissRequest = { choosing = false },
                title = { Text("Pick one") },
                confirmButton = {
                    Row {
                        TextButton(onClick = { choice = "later"; choosing = false }) { Text("Later") }
                        TextButton(onClick = { choice = "ok"; choosing = false }) { Text("OK") }
                    }
                },
                dismissButton = {
                    TextButton(onClick = { choice = "cancel"; choosing = false }) { Text("Cancel") }
                },
            )
        }

        Divider()

        // Counter for accessibility_id testing
        Text(
            "$counter",
            fontSize = 24.sp,
            modifier = Modifier.semantics { contentDescription = "counter-b" }
        )

        Row(horizontalArrangement = Arrangement.spacedBy(16.dp)) {
            Button(
                onClick = { counter++ },
                modifier = Modifier.semantics { contentDescription = "increment-b" }
            ) {
                Text("Increment")
            }

            Button(
                onClick = { counter-- },
                modifier = Modifier.semantics { contentDescription = "decrement-b" }
            ) {
                Text("Decrement")
            }
        }

        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            Text("Test Toggle")
            Switch(
                checked = toggleOn,
                onCheckedChange = { toggleOn = it },
                modifier = Modifier.semantics { contentDescription = "toggle-b" }
            )
        }

        Divider()

        // Photo-library read → render dimensions. add_media pushes the fixture
        // image into the gallery (indexed into MediaStore); this section reads
        // it back and renders its pixel size, the observable result the
        // add_media e2e asserts.
        // Each permission request below shows the OS prompt while the
        // permission is undecided, and renders the answer here. The
        // permissions e2e set the state with `launch` `permissions`. One row
        // with Dims, so the native list below keeps two items on screen.
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(
                "Dims: $galleryDims",
                fontSize = 12.sp,
                // Meet the 24dp min touch-target (the Compose Button below is
                // already 48dp by Material default; the bare Text label isn't).
                modifier = Modifier
                    .heightIn(min = 24.dp)
                    .semantics { contentDescription = "dims-b" }
            )
            Text("Camera: $camera", fontSize = 12.sp)
            Text("Notifications: $notify", fontSize = 12.sp)
        }

        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(
                onClick = { galleryDims = loadGalleryDims(context) },
                modifier = Modifier.semantics { contentDescription = "load-gallery" }
            ) {
                Text("Load")
            }
            Button(onClick = { requestCamera.launch(Manifest.permission.CAMERA) }) {
                Text("Camera")
            }
            Button(onClick = {
                // Below Android 13 notifications need no runtime permission.
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    requestNotify.launch(Manifest.permission.POST_NOTIFICATIONS)
                } else {
                    notify = "granted"
                }
            }) {
                Text("Notify")
            }
        }

        Divider()

        Text(
            "Native Scroll List",
            fontSize = 18.sp,
            modifier = Modifier.semantics { contentDescription = "native-list-title" }
        )

        // Native LazyColumn in a fixed-height container — items beyond 200dp are clipped
        LazyColumn(
            modifier = Modifier
                .height(200.dp)
                .fillMaxWidth()
                .semantics { contentDescription = "native-list" }
        ) {
            items((0..49).toList()) { index ->
                Text(
                    "Native Item $index",
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(horizontal = 16.dp, vertical = 8.dp)
                        .semantics { contentDescription = "native-item-$index" }
                )
            }
        }
    }
}

/// Reads the photo library and returns the pixel size of the first image
/// within SMALL_MAX on both axes, as "<w>x<h>". The e2e pre-grants the
/// permission (`pm grant`) so the check passes with no prompt; if it isn't
/// granted returns "denied", no matching image "none", and a query failure
/// "E:<short err>".
private fun loadGalleryDims(context: Context): String {
    val permission = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
        Manifest.permission.READ_MEDIA_IMAGES
    } else {
        Manifest.permission.READ_EXTERNAL_STORAGE
    }
    if (ContextCompat.checkSelfPermission(context, permission) !=
        PackageManager.PERMISSION_GRANTED
    ) {
        return "denied"
    }
    return try {
        val projection = arrayOf(
            MediaStore.Images.Media.WIDTH,
            MediaStore.Images.Media.HEIGHT,
        )
        val selection =
            "${MediaStore.Images.Media.WIDTH} <= ? AND ${MediaStore.Images.Media.HEIGHT} <= ?"
        val args = arrayOf(SMALL_MAX.toString(), SMALL_MAX.toString())
        context.contentResolver.query(
            MediaStore.Images.Media.EXTERNAL_CONTENT_URI,
            projection,
            selection,
            args,
            null,
        )?.use { cursor ->
            if (cursor.moveToFirst()) {
                val width = cursor.getInt(cursor.getColumnIndexOrThrow(MediaStore.Images.Media.WIDTH))
                val height = cursor.getInt(cursor.getColumnIndexOrThrow(MediaStore.Images.Media.HEIGHT))
                return "${width}x${height}"
            }
        }
        "none"
    } catch (e: Exception) {
        "E:${(e.message ?: e.javaClass.simpleName).take(20)}"
    }
}
