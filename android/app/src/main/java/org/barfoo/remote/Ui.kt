package org.barfoo.remote

import android.Manifest
import android.app.Activity
import android.content.Context
import android.os.Build
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.AssistChip
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.LocalRippleConfiguration
import androidx.compose.material3.RippleConfiguration
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.ScrollableTabRow
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Tab
import androidx.compose.material3.Text
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.material.ripple.RippleAlpha
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay

fun time(seconds: Double): String {
    val s = seconds.coerceAtLeast(0.0).toLong()
    return if (s >= 3600) "%d:%02d:%02d".format(s / 3600, s / 60 % 60, s % 60) else "%d:%02d".format(s / 60, s % 60)
}

/** "FLAC 96 kHz 24 bit 6 ch" */
fun format(t: Track): String {
    val khz = if (t.rate % 1000 == 0) "${t.rate / 1000}" else "%.1f".format(t.rate / 1000.0)
    val bits = if (t.bits > 0) " ${t.bits} bit" else ""
    return "${t.codec} $khz kHz$bits ${t.channels} ch"
}

/**
 * barfoo's own colours, in place of the ones Android takes from the wallpaper (which can be
 * faint): a strong blue, with white text on it clearly readable (about 6:1 in light mode, 4.9:1
 * in dark) and the playing track standing out.
 */
private val LightColors = lightColorScheme(
    primary = Color(0xFF1A56DB),
    onPrimary = Color.White,
    primaryContainer = Color(0xFFD6E2FF),
    onPrimaryContainer = Color(0xFF0A2A7A),
    secondaryContainer = Color(0xFFD6E2FF),
    onSecondaryContainer = Color(0xFF0A2A7A),
    // Neutral, not Material's default pink-tinged white.
    background = Color(0xFFFBFCFF),
    surface = Color(0xFFFBFCFF),
)

private val DarkColors = darkColorScheme(
    primary = Color(0xFF3366F0),
    onPrimary = Color.White,
    primaryContainer = Color(0xFF1E3F99),
    onPrimaryContainer = Color(0xFFDCE6FF),
    secondaryContainer = Color(0xFF1E3F99),
    onSecondaryContainer = Color(0xFFDCE6FF),
)

/** The interface is the one for televisions. */
val LocalTv = staticCompositionLocalOf { false }

/** On a television the remote begins here, and again each time that [key] changes, while [on]. */
@Composable
fun Modifier.begin(key: Any? = Unit, on: Boolean = true): Modifier {
    if (!LocalTv.current) return this
    val focus = remember { FocusRequester() }
    LaunchedEffect(key, on) {
        delay(50)
        if (on) runCatching { focus.requestFocus() }
    }
    return focusRequester(focus)
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun App(discovery: Discovery, foreground: () -> Boolean) {
    val scope = rememberCoroutineScope()
    val remote = remember { Remote(scope, foreground) }
    val context = LocalContext.current
    val prefs = remember { context.getSharedPreferences("barfoo", Context.MODE_PRIVATE) }
    // Of a television: what was chosen, else what this device looks like.
    var tv by remember { mutableStateOf(if (prefs.contains("tv")) prefs.getBoolean("tv", false) else television(context)) }
    fun interfaceIs(television: Boolean) {
        prefs.edit().putBoolean("tv", television).apply()
        tv = television
    }
    // A television's screen is all for the app; a box may have bars like a tablet's.
    val view = LocalView.current
    LaunchedEffect(tv) {
        val bars = (context as? Activity)?.window?.let { WindowCompat.getInsetsController(it, view) } ?: return@LaunchedEffect
        bars.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        if (tv) bars.hide(WindowInsetsCompat.Type.systemBars()) else bars.show(WindowInsetsCompat.Type.systemBars())
    }
    val dark = isSystemInDarkTheme()
    val colors = when {
        dark || tv -> DarkColors
        else -> LightColors
    }
    // On a television what the remote is on must be seen from across the room.
    val ripple = if (tv) RippleConfiguration(PlayingColor, RippleAlpha(0.5f, 0.45f, 0.2f, 0.5f)) else LocalRippleConfiguration.current
    MaterialTheme(colorScheme = colors) {
        CompositionLocalProvider(LocalTv provides tv, LocalRippleConfiguration provides ripple) {
            Surface(Modifier.fillMaxSize()) {
                // Televisions may cut the picture's edges off.
                Box(Modifier.fillMaxSize().safeDrawingPadding().then(if (tv) Modifier.padding(horizontal = 32.dp, vertical = 18.dp) else Modifier)) {
                    // "remote": control a barfoo on the network. "player": barfoo runs on this device.
                    var mode by remember { mutableStateOf(prefs.getString("mode", null)) }
                    // 0 = playlists, 1 = adding music, 2 = search, 3 = format test, 4 = music sources,
                    // 5 = settings (Player mode), 6 = ISO Track Loading
                    var screen by remember { mutableStateOf(0) }
                    // The renderer a test from Player mode's Settings is for.
                    var testing by remember { mutableStateOf<Device?>(null) }
                    // The engine's notification, with its Quit, needs permission on Android 13 and later.
                    // One posted before the answer stays hidden, so the engine's service posts it again.
                    val notify = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
                        if (granted && mode == "player") Engine.start(context)
                    }
                    fun choose(m: String?) {
                        if (m == "player" && Build.VERSION.SDK_INT >= 33) notify.launch(Manifest.permission.POST_NOTIFICATIONS)
                        prefs.edit().putString("mode", m).apply()
                        remote.disconnect()
                        if (m != "player") Engine.stop(context)
                        screen = 0
                        mode = m
                    }
                    val local = mode == "player"
                    LaunchedEffect(mode) {
                        if (local) {
                            Engine.start(context)
                            remote.connect(Engine.player)
                        }
                    }
                    // Back on screen after the engine was quit from its notification: start it again.
                    LifecycleEventEffect(Lifecycle.Event.ON_START) {
                        if (local && !EngineService.running) Engine.start(context)
                    }
                    when {
                        mode == null -> ModeChoice { choose(it) }
                        local && screen == 4 -> SourcesScreen { screen = 5 }
                        remote.player == null -> PlayerList(discovery, remote) { choose(null) }
                        local && screen == 5 -> SettingsScreen(
                            remote, sources = { screen = 4 }, iso = { screen = 6 }, test = { testing = it; screen = 3 }, close = { screen = 0 },
                        )
                        local && screen == 6 -> IsoScreen(remote) { screen = 5 }
                        screen == 1 -> if (tv) TvBrowser(remote) { screen = 0 } else Browser(remote) { screen = 0 }
                        screen == 2 -> if (tv) TvSearch(remote) { screen = 0 } else Search(remote) { screen = 0 }
                        // In Player mode the format test opens from Settings, and goes back there.
                        screen == 3 -> FormatTestScreen(remote, if (local) testing else null) { screen = if (local) 5 else 0 }
                        tv -> TvScreen(
                            remote, local, browse = { screen = 1 }, search = { screen = 2 }, test = { screen = 3 }, settings = { screen = 5 },
                            changeMode = { choose(null) }, phone = { interfaceIs(false) },
                        )
                        else -> PlayerScreen(
                            remote, browse = { screen = 1 }, search = { screen = 2 }, test = { screen = 3 },
                            local = local, settings = { screen = 5 }, changeMode = { choose(null) }, television = { interfaceIs(true) },
                        )
                    }
                }
            }
        }
    }
}

/** The first screen: control a barfoo elsewhere, or play on this device. */
@Composable
fun ModeChoice(choose: (String) -> Unit) {
    Column(Modifier.fillMaxSize().padding(24.dp), verticalArrangement = Arrangement.Center) {
        Text("barfoo", style = MaterialTheme.typography.headlineMedium)
        Spacer(Modifier.size(24.dp))
        MainButton(onClick = { choose("remote") }, modifier = Modifier.fillMaxWidth()) { Text("Remote Control") }
        Text(
            "Control barfoo on a computer, and play its music on this device if you like.",
            Modifier.padding(top = 4.dp, bottom = 20.dp),
            style = MaterialTheme.typography.bodySmall,
        )
        MainButton(onClick = { choose("player") }, modifier = Modifier.fillMaxWidth().begin()) { Text("Player") }
        Text(
            "barfoo runs on this device: music from SMB and NFS shares and this device's storage, played here or on a DLNA amp.",
            Modifier.padding(top = 4.dp),
            style = MaterialTheme.typography.bodySmall,
        )
    }
}

/** The players found on the network, plus a box for typing an address by hand. */
@Composable
fun PlayerList(discovery: Discovery, remote: Remote, changeMode: () -> Unit) {
    val prefs = LocalContext.current.getSharedPreferences("barfoo", Context.MODE_PRIVATE)
    var address by remember { mutableStateOf(prefs.getString("address", "") ?: "") }
    fun connect() {
        val text = address.trim()
        val port = text.substringAfterLast(':', "").toIntOrNull()
        val host = if (port != null) text.substringBeforeLast(':') else text
        prefs.edit().putString("address", text).apply()
        remote.connect(Player(host, host, port ?: DEFAULT_PORT))
    }
    Column(Modifier.fillMaxSize().padding(16.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text("barfoo players", style = MaterialTheme.typography.headlineSmall, modifier = Modifier.weight(1f))
            PlainButton(onClick = changeMode, modifier = Modifier.begin()) { Text("Change mode") }
        }
        Spacer(Modifier.size(12.dp))
        if (discovery.players.isEmpty()) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                Spacer(Modifier.width(12.dp))
                Text("Searching the network…")
            }
        }
        LazyColumn(Modifier.weight(1f)) {
            itemsIndexed(discovery.players, key = { _, p -> p.name }) { i, p ->
                Column((if (i == 0) Modifier.begin() else Modifier).fillMaxWidth().clickable { remote.connect(p) }.padding(vertical = 12.dp)) {
                    Text(p.name, style = MaterialTheme.typography.titleMedium)
                    Text("${p.host}:${p.port}", style = MaterialTheme.typography.bodySmall)
                }
                HorizontalDivider()
            }
        }
        remote.message?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        Row(verticalAlignment = Alignment.CenterVertically) {
            OutlinedTextField(
                value = address,
                onValueChange = { address = it },
                label = { Text("Or enter an address") },
                singleLine = true,
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Go),
                keyboardActions = KeyboardActions(onGo = { if (address.isNotBlank()) connect() }),
                modifier = Modifier.weight(1f).remoteField(),
            )
            Spacer(Modifier.width(8.dp))
            MainButton(
                enabled = address.isNotBlank(),
                onClick = { connect() },
            ) { Text("Connect") }
        }
    }
}

/** An output to choose. */
class Output(val label: String, val current: Boolean, val choose: () -> Unit)

/** The outputs of the player, all but this phone. [local]: it is the one on this device. */
fun outputs(remote: Remote, local: Boolean, context: Context): List<Output> {
    val status = remote.status
    val out = status?.output
    fun own(label: String, key: String) = Output(label, out == key) {
        if (local) Engine.saveHdmi(context, key == "hdmi")
        if (out != key) remote.act { it.output(key) }
    }
    val list = mutableListOf(own(if (local) "System (Android)" else "System (PipeWire)", "pipewire"))
    if (!local || out == "hdmi" || Hdmi.offered(context)) list += own("HDMI (bit-perfect)", "hdmi")
    // In Player mode only the renderers found by a search (Settings), by name; the
    // engine's stand-in for "whichever answers first" (no id) isn't offered.
    val devices = (status?.devices ?: listOf()).filter { !local || it.id.isNotEmpty() }
    devices.forEach { d ->
        val current = out == "dlna" && status?.device == d
        list += Output(d.name, current) { if (!current) remote.act { it.dlnaOutput(d) } }
    }
    // None found yet, or a barfoo too old to list them.
    if (devices.isEmpty() && !local) list += Output("DLNA amp", out == "dlna") { if (out != "dlna") remote.act { it.output("dlna") } }
    return list
}

/** The output in use, in a word or two. [mine]: it is a phone, this one. */
fun outputName(status: Status?, mine: Boolean): String = when (status?.output) {
    "dlna" -> status.device?.name ?: "DLNA amp"
    "pipewire" -> "System"
    "phone" -> when {
        mine -> "This phone"
        status.stream != null -> "Another phone"
        else -> "Phone"
    }
    null -> "Output"
    else -> "HDMI"
}

/** ReplayGain's modes: barfoo's names for them, those shown, and what they do. */
val gainModes = listOf(
    Triple("off", "Off", "Tracks play as they are."),
    Triple("track", "Track", "Every track equally loud."),
    Triple("album", "Album", "Albums equally loud, their tracks as they were made."),
    Triple("auto", "By order", "Album gain in order, track gain on shuffle."),
)

@OptIn(ExperimentalFoundationApi::class)
@Composable
fun PlayerScreen(
    remote: Remote,
    browse: () -> Unit,
    search: () -> Unit,
    test: () -> Unit,
    /** Player mode: barfoo runs on this device. */
    local: Boolean = false,
    /** Player mode's Settings screen (DLNA devices, music sources, ISO Track Loading, format test). */
    settings: () -> Unit = {},
    changeMode: () -> Unit = {},
    /** Go over to the television's interface. */
    television: () -> Unit = {},
) {
    val status = remote.status
    val selected = remote.selected
    var menu by remember { mutableStateOf(false) }
    // 1 = new playlist, 2 = rename playlist
    var naming by remember { mutableStateOf(0) }
    var confirm by remember { mutableStateOf<Pair<String, () -> Unit>?>(null) }
    // Asking which quality to play at on this phone.
    var asking by remember { mutableStateOf(false) }
    // The list of outputs is open.
    var outputs by remember { mutableStateOf(false) }
    // Choosing how ReplayGain is applied.
    var gains by remember { mutableStateOf(false) }
    val context = LocalContext.current
    val me = remember { PhonePlayback.clientId(context) }
    val onPhone = status?.output == "phone"
    val mine = onPhone && status?.stream?.client == me
    // The notification needs permission on Android 13 and later; playback works without it.
    val notify = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {}
    fun playHere(quality: String) {
        if (Build.VERSION.SDK_INT >= 33) notify.launch(Manifest.permission.POST_NOTIFICATIONS)
        val p = remote.player ?: return
        remote.act { it.phoneOutput(me, quality) }
        PhonePlayback.start(context, p)
    }
    // Back in the app while this phone is the output (after the app was closed, say): make
    // sure the playback service is there.
    LaunchedEffect(mine) {
        val p = remote.player
        if (mine && p != null && !PhonePlayback.running) PhonePlayback.start(context, p)
    }
    // In Player mode there is nothing to go back to: Back leaves the app, which keeps playing.
    BackHandler(enabled = !local) { remote.disconnect() }

    Column(Modifier.fillMaxSize()) {
        Row(Modifier.padding(start = 16.dp, end = 4.dp, top = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(
                status?.name ?: remote.player?.name ?: "",
                style = MaterialTheme.typography.titleLarge,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            Glyph(Shape.SEARCH, 48, search)
            FilterChip(
                selected = status?.shuffle == true,
                onClick = { val on = status?.shuffle != true; remote.act { it.shuffle(on) } },
                label = { Text("Shuffle") },
            )
            Spacer(Modifier.width(8.dp))
            // Tapping lists the outputs to choose from; this phone asks for a quality first.
            Box {
                AssistChip(
                    onClick = { outputs = true },
                    label = {
                        val name = outputName(status, mine)
                        Row {
                            Text(name, Modifier.widthIn(max = 110.dp), maxLines = 1, overflow = TextOverflow.Ellipsis)
                            Text(" ▾")
                        }
                    },
                )
                DropdownMenu(expanded = outputs, onDismissRequest = { outputs = false }) {
                    @Composable
                    fun choice(label: String, current: Boolean, choose: () -> Unit) = DropdownMenuItem(
                        text = { Text(if (current) "$label ✓" else label) },
                        onClick = { outputs = false; choose() },
                    )
                    outputs(remote, local, context).forEach { choice(it.label, it.current, it.choose) }
                    if (!local) choice("This phone…", mine) { asking = true }
                }
            }
            Box {
                PlainButton(onClick = { menu = true }) { Text("⋮", style = MaterialTheme.typography.titleLarge) }
                DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                    fun item(label: String, enabled: Boolean = true, action: () -> Unit) = Triple(label, enabled, action)
                    val name = remote.playlists.firstOrNull { it.id == selected }?.name ?: ""
                    (listOf(
                        item("Add music…", selected != null, browse),
                        item("ReplayGain…", status?.gain != null) { gains = true },
                        item("New playlist") { naming = 1 },
                        item("Rename playlist", selected != null) { naming = 2 },
                        item("Clear playlist", selected != null) {
                            confirm = "Remove every track from \"$name\"?" to { remote.act { it.clear(selected!!) } }
                        },
                        item("Delete playlist", selected != null) {
                            confirm = "Delete the playlist \"$name\"?" to { remote.act { it.delete(selected!!) } }
                        },
                    ) + (
                        if (local) listOf(item("Settings…", action = settings), item("Change mode", action = changeMode))
                        else listOf(item("Test formats…", action = test), item("Disconnect") { remote.disconnect() })
                    ) + item("TV interface", action = television)).forEach { (label, enabled, action) ->
                        DropdownMenuItem(text = { Text(label) }, enabled = enabled, onClick = { menu = false; action() })
                    }
                }
            }
        }

        if (remote.playlists.isNotEmpty()) {
            val index = remote.playlists.indexOfFirst { it.id == selected }.coerceAtLeast(0)
            ScrollableTabRow(selectedTabIndex = index, edgePadding = 8.dp) {
                remote.playlists.forEach { p ->
                    Tab(selected = p.id == selected, onClick = { remote.select(p.id) }, text = { Text(p.name, maxLines = 1) })
                }
            }
        }

        val playingId = if (status?.playlist == selected) status?.track?.id else null
        // Follow playback: each new track scrolls the list to it, a couple of rows down.
        val list = rememberLazyListState()
        LaunchedEffect(remote.follow) {
            val s = remote.status ?: return@LaunchedEffect
            val i = s.index ?: return@LaunchedEffect
            if (remote.follow == 0L || s.playlist != remote.selected || i >= remote.tracks.size) return@LaunchedEffect
            val target = (i - 2).coerceAtLeast(0)
            val near = list.layoutInfo.visibleItemsInfo.any { kotlin.math.abs(it.index - target) < 30 }
            if (near) list.animateScrollToItem(target) else list.scrollToItem(target)
        }
        LazyColumn(Modifier.weight(1f), state = list) {
            if (remote.tracks.isEmpty() && status != null) {
                item {
                    Text(
                        "This playlist is empty. Use ⋮ → Add music… to fill it.",
                        Modifier.fillMaxWidth().padding(32.dp),
                        textAlign = TextAlign.Center,
                    )
                }
            }
            itemsIndexed(remote.tracks, key = { _, t -> t.id }) { i, t ->
                val playing = t.id == playingId
                Row(
                    Modifier
                        .fillMaxWidth()
                        .combinedClickable(
                            onClick = { selected?.let { pl -> remote.act { it.play(pl, i) } } },
                            onLongClick = {
                                confirm = "Remove \"${t.title}\" from the playlist?" to {
                                    selected?.let { pl -> remote.act { it.remove(pl, listOf(t.id)) } }
                                }
                            },
                        )
                        .padding(horizontal = 16.dp, vertical = 8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(Modifier.weight(1f)) {
                        Text(
                            (if (playing) "▶ " else "") + t.title,
                            fontWeight = if (playing) FontWeight.Bold else FontWeight.Normal,
                            color = if (playing) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurface,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                        Text(
                            listOf(t.artist, t.album, t.year).filter { it.isNotEmpty() }.joinToString(" · "),
                            style = MaterialTheme.typography.bodySmall,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    Spacer(Modifier.width(12.dp))
                    Column(horizontalAlignment = Alignment.End) {
                        Text(time(t.duration), style = MaterialTheme.typography.bodyMedium)
                        Text(format(t), style = MaterialTheme.typography.labelSmall)
                    }
                }
            }
        }

        HorizontalDivider()
        if (status?.testing == true) {
            PlainButton(onClick = test, modifier = Modifier.fillMaxWidth()) { Text("A format test is running: show it") }
        }
        remote.message?.let {
            Text(it, Modifier.padding(horizontal = 16.dp, vertical = 4.dp), color = MaterialTheme.colorScheme.error)
        }
        status?.error?.takeIf { it.isNotEmpty() }?.let {
            Text(it, Modifier.padding(horizontal = 16.dp, vertical = 4.dp), color = MaterialTheme.colorScheme.error)
        }
        NowPlaying(remote)
    }

    if (naming != 0) {
        val rename = naming == 2
        val current = remote.playlists.firstOrNull { it.id == selected }?.name ?: ""
        NameDialog(if (rename) "Rename playlist" else "New playlist", if (rename) current else "") { name ->
            naming = 0
            if (name != null) {
                if (rename) selected?.let { pl -> remote.act { it.rename(pl, name) } } else remote.act { it.create(name) }
            }
        }
    }
    if (asking) {
        val current = status?.stream?.quality?.takeIf { mine }
        AlertDialog(
            onDismissRequest = { asking = false },
            title = { Text("Play on this phone") },
            text = {
                Column {
                    Text("Choose the quality. It keeps playing with the screen off.")
                    Spacer(Modifier.size(12.dp))
                    QualityChoice("Low", "MP3 (LAME V4), about 165 kbps. Light on data.", current == "low") {
                        asking = false
                        playHere("low")
                    }
                    QualityChoice(
                        "High",
                        "The original file when the phone plays it and it is CD quality or less; otherwise FLAC, 16-bit stereo.",
                        current == "high",
                    ) {
                        asking = false
                        playHere("high")
                    }
                }
            },
            confirmButton = {},
            dismissButton = { PlainButton(onClick = { asking = false }) { Text("Cancel") } },
        )
    }
    if (gains) {
        AlertDialog(
            onDismissRequest = { gains = false },
            title = { Text("ReplayGain") },
            text = {
                Column {
                    Text("On the System output only: the others play every sample as it is.")
                    Spacer(Modifier.size(12.dp))
                    gainModes.forEach { (key, label, about) ->
                        QualityChoice(label, about, status?.gain == key) {
                            gains = false
                            remote.act { it.gain(key) }
                        }
                    }
                }
            },
            confirmButton = {},
            dismissButton = { PlainButton(onClick = { gains = false }) { Text("Cancel") } },
        )
    }
    confirm?.let { (question, action) ->
        AlertDialog(
            onDismissRequest = { confirm = null },
            text = { Text(question) },
            confirmButton = { PlainButton(onClick = { confirm = null; action() }) { Text("Yes") } },
            dismissButton = { PlainButton(onClick = { confirm = null }) { Text("No") } },
        )
    }
}

/** One choice in the quality question. */
@Composable
fun QualityChoice(name: String, detail: String, current: Boolean, onClick: () -> Unit) {
    Column(Modifier.fillMaxWidth().clickable(onClick = onClick).padding(vertical = 10.dp)) {
        Text(if (current) "$name (now)" else name, style = MaterialTheme.typography.titleMedium)
        Text(detail, style = MaterialTheme.typography.bodySmall)
    }
}

/** Track title, seek bar and transport buttons. */
@Composable
fun NowPlaying(remote: Remote) {
    val status = remote.status
    val track = status?.track
    val stopped = status == null || status.state == "stopped"
    // Position being dragged to, until the finger lifts.
    var drag by remember { mutableStateOf<Float?>(null) }
    val duration = (status?.duration ?: 0.0).toFloat().coerceAtLeast(1f)
    val position = (drag ?: (status?.position ?: 0.0).toFloat()).coerceIn(0f, duration)

    Column(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            remote.cover?.takeIf { !stopped }?.let {
                Image(it, null, Modifier.padding(end = 12.dp).size(56.dp), contentScale = ContentScale.Fit)
            }
            Column(Modifier.weight(1f)) {
                Text(
                    track?.title ?: "Stopped",
                    style = MaterialTheme.typography.titleMedium,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    if (track == null) "" else listOf(track.artist, track.album).filter { it.isNotEmpty() }.joinToString(" · "),
                    style = MaterialTheme.typography.bodySmall,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                if (!stopped) {
                    Text(status?.info ?: "", style = MaterialTheme.typography.labelSmall, maxLines = 1, overflow = TextOverflow.Ellipsis)
                }
            }
        }
        Slider(
            value = position,
            onValueChange = { drag = it },
            onValueChangeFinished = {
                drag?.let { p -> remote.act { it.seek(p.toDouble()) } }
                drag = null
            },
            valueRange = 0f..duration,
            enabled = !stopped,
        )
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
            Text(time(position.toDouble()), style = MaterialTheme.typography.labelMedium)
            Text(time(status?.duration ?: 0.0), style = MaterialTheme.typography.labelMedium)
        }
        // The amp's own volume, when it is the output.
        if (status?.output == "dlna" && status.volume != null) {
            var level by remember { mutableStateOf<Float?>(null) }
            val muted = status.muted == true
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                PlainButton(onClick = { remote.act { it.mute(!muted) } }) {
                    Text(if (muted) "Unmute" else "Mute")
                }
                Slider(
                    value = level ?: status.volume.toFloat(),
                    onValueChange = { level = it },
                    onValueChangeFinished = {
                        level?.let { v -> remote.act { it.volume(v.toInt()) } }
                        level = null
                    },
                    valueRange = 0f..100f,
                    modifier = Modifier.weight(1f),
                )
                Text("${(level ?: status.volume.toFloat()).toInt()}", Modifier.width(36.dp), textAlign = TextAlign.End)
            }
        }
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceEvenly, verticalAlignment = Alignment.CenterVertically) {
            Glyph(Shape.PREV) { remote.act { it.prev() } }
            Glyph(Shape.STOP) { remote.act { it.stop() } }
            Glyph(if (status?.state == "playing") Shape.PAUSE else Shape.PLAY) {
                val playlist = remote.selected
                if (!stopped) remote.act { it.pause() } else if (playlist != null) remote.act { it.play(playlist, 0) }
            }
            Glyph(Shape.NEXT) { remote.act { it.next() } }
        }
    }
}

enum class Shape { PLAY, PAUSE, STOP, NEXT, PREV, SEARCH }

/** A transport button, drawn rather than taken from an icon font. */
@Composable
fun Glyph(shape: Shape, box: Int = 64, onClick: () -> Unit) {
    val color = MaterialTheme.colorScheme.onSurface
    IconButton(onClick = onClick, modifier = Modifier.size(box.dp)) {
        Canvas(Modifier.size(22.dp)) {
            val w = size.width
            val h = size.height
            fun triangle(base: Float, tip: Float) = drawPath(
                Path().apply {
                    moveTo(base, 0f)
                    lineTo(tip, h / 2)
                    lineTo(base, h)
                    close()
                },
                color,
            )
            fun bar(x: Float, width: Float) = drawRect(color, Offset(x, 0f), Size(width, h))
            when (shape) {
                Shape.PLAY -> triangle(w * 0.15f, w * 0.95f)
                Shape.PAUSE -> {
                    bar(w * 0.12f, w * 0.28f)
                    bar(w * 0.60f, w * 0.28f)
                }
                Shape.STOP -> drawRect(color, Offset(w * 0.1f, h * 0.1f), Size(w * 0.8f, h * 0.8f))
                Shape.NEXT -> {
                    triangle(w * 0.05f, w * 0.75f)
                    bar(w * 0.78f, w * 0.17f)
                }
                Shape.PREV -> {
                    triangle(w * 0.95f, w * 0.25f)
                    bar(w * 0.05f, w * 0.17f)
                }
                Shape.SEARCH -> {
                    val stroke = w * 0.12f
                    drawCircle(color, radius = w * 0.3f, center = Offset(w * 0.4f, h * 0.4f), style = Stroke(stroke))
                    drawLine(color, Offset(w * 0.62f, h * 0.62f), Offset(w * 0.92f, h * 0.92f), strokeWidth = stroke * 1.3f)
                }
            }
        }
    }
}

@Composable
fun NameDialog(title: String, initial: String, done: (String?) -> Unit) {
    // Begun after the name there is.
    var field by remember { mutableStateOf(TextFieldValue(initial, TextRange(initial.length))) }
    val name = field.text
    AlertDialog(
        onDismissRequest = { done(null) },
        title = { Text(title) },
        text = {
            OutlinedTextField(
                value = field, onValueChange = { field = it }, singleLine = true, modifier = Modifier.begin().remoteField(),
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Done),
                keyboardActions = KeyboardActions(onDone = { if (name.isNotBlank()) done(name.trim()) }),
            )
        },
        confirmButton = { PlainButton(enabled = name.isNotBlank(), onClick = { done(name.trim()) }) { Text("OK") } },
        dismissButton = { PlainButton(onClick = { done(null) }) { Text("Cancel") } },
    )
}

/** Walk the player's library folders and add a folder or single files to the playlist. */
@Composable
fun Browser(remote: Remote, close: () -> Unit) {
    val context = LocalContext.current
    var path by remember { mutableStateOf("") }
    var folder by remember { mutableStateOf<Folder?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    val playlist = remote.selected

    // The folder that was open before one that couldn't be read.
    var before by remember { mutableStateOf("") }

    LaunchedEffect(path) {
        try {
            folder = remote.browse(path)
            before = path
            error = null
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            folder = null
            error = e.message ?: "Could not read the folder"
        }
    }
    val up = {
        val parent = folder?.parent
        when {
            folder == null && path != before -> path = before
            parent == null -> close()
            else -> path = parent
        }
    }
    BackHandler(onBack = up)

    Column(Modifier.fillMaxSize()) {
        Row(Modifier.padding(horizontal = 4.dp, vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            PlainButton(onClick = up) { Text("←", style = MaterialTheme.typography.titleLarge) }
            Text(
                if (path.isEmpty()) "Library" else path.substringAfterLast('/'),
                style = MaterialTheme.typography.titleMedium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            if (path.isNotEmpty() && playlist != null) {
                MainButton(onClick = {
                    val folderPath = path
                    remote.act { it.add(playlist, listOf(folderPath)) }
                    Toast.makeText(context, "Adding ${folderPath.substringAfterLast('/')}", Toast.LENGTH_SHORT).show()
                    close()
                }) { Text("Add folder") }
            }
            PlainButton(onClick = close) { Text("Done") }
        }
        HorizontalDivider()
        error?.let { Text(it, Modifier.padding(16.dp), color = MaterialTheme.colorScheme.error) }
        val f = folder
        LazyColumn(Modifier.weight(1f)) {
            if (f != null) {
                items(f.dirs, key = { it.path }) { d ->
                    Text(
                        "▸  ${d.name}",
                        Modifier.fillMaxWidth().clickable { path = d.path }.padding(horizontal = 16.dp, vertical = 14.dp),
                        fontWeight = FontWeight.Medium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                items(f.files, key = { it.path }) { file ->
                    Text(
                        file.name,
                        Modifier
                            .fillMaxWidth()
                            .clickable(enabled = playlist != null) {
                                remote.act { it.add(playlist!!, listOf(file.path)) }
                                Toast.makeText(context, "Added ${file.name}", Toast.LENGTH_SHORT).show()
                            }
                            .padding(horizontal = 16.dp, vertical = 12.dp),
                        style = MaterialTheme.typography.bodyMedium,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
    }
}

/**
 * Search the player's playlists, with the same rules as its search window: every word must
 * appear somewhere in the track, `artist:name` limits a word to one field, `-word` excludes it.
 * Tapping a result plays it; the playlist then follows it.
 */
@Composable
fun Search(remote: Remote, close: () -> Unit) {
    val prefs = LocalContext.current.getSharedPreferences("barfoo", Context.MODE_PRIVATE)
    var all by remember { mutableStateOf(prefs.getBoolean("search.all", false)) }
    var results by remember { mutableStateOf<Results?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    val playlist = remote.selected
    val query = remote.query
    val names = remote.playlists.associate { it.id to it.name }
    val focus = remember { FocusRequester() }
    val keyboard = LocalSoftwareKeyboardController.current
    BackHandler(onBack = close)

    LaunchedEffect(Unit) { focus.requestFocus() }
    LaunchedEffect(query, all, playlist) {
        if (query.isBlank()) {
            results = null
            error = null
            return@LaunchedEffect
        }
        // Wait for a pause in the typing.
        delay(250)
        try {
            results = remote.search(query.trim(), if (all) null else playlist)
            error = null
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            error = e.message ?: "Search failed"
        }
    }

    Column(Modifier.fillMaxSize()) {
        Row(Modifier.padding(horizontal = 4.dp, vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            PlainButton(onClick = close) { Text("←", style = MaterialTheme.typography.titleLarge) }
            OutlinedTextField(
                value = query,
                onValueChange = { remote.query = it },
                placeholder = { Text("Artist, title, album, year…") },
                singleLine = true,
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search),
                keyboardActions = KeyboardActions(onSearch = { keyboard?.hide() }),
                modifier = Modifier.weight(1f).padding(end = 8.dp).focusRequester(focus),
            )
        }
        Row(Modifier.padding(horizontal = 16.dp), verticalAlignment = Alignment.CenterVertically) {
            FilterChip(
                selected = !all,
                onClick = { all = false; prefs.edit().putBoolean("search.all", false).apply() },
                label = { Text("This playlist") },
            )
            Spacer(Modifier.width(8.dp))
            FilterChip(
                selected = all,
                onClick = { all = true; prefs.edit().putBoolean("search.all", true).apply() },
                label = { Text("All playlists") },
            )
            Spacer(Modifier.weight(1f))
            val r = results
            Text(
                when {
                    query.isBlank() || r == null -> ""
                    r.count == 0 -> "No matches"
                    r.count > r.hits.size -> "${r.count} matches, first ${r.hits.size}"
                    r.count == 1 -> "1 match"
                    else -> "${r.count} matches"
                },
                style = MaterialTheme.typography.labelMedium,
            )
        }
        HorizontalDivider(Modifier.padding(top = 4.dp))
        error?.let { Text(it, Modifier.padding(16.dp), color = MaterialTheme.colorScheme.error) }
        if (query.isBlank()) {
            Text(
                "Every word must match. artist:name, album:name or year:1973 limit a word to one field; -word leaves matches out.",
                Modifier.fillMaxWidth().padding(32.dp),
                textAlign = TextAlign.Center,
                style = MaterialTheme.typography.bodySmall,
            )
        }
        LazyColumn(Modifier.weight(1f)) {
            items(results?.hits ?: listOf(), key = { "${it.playlist}:${it.index}" }) { h ->
                val t = h.track
                Row(
                    Modifier
                        .fillMaxWidth()
                        .clickable {
                            keyboard?.hide()
                            remote.act { it.play(h.playlist, h.index) }
                            close()
                        }
                        .padding(horizontal = 16.dp, vertical = 8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(Modifier.weight(1f)) {
                        Text(t.title, maxLines = 1, overflow = TextOverflow.Ellipsis)
                        val where = if (all) names[h.playlist] ?: "" else ""
                        Text(
                            listOf(t.artist, t.album, t.year, where).filter { it.isNotEmpty() }.joinToString(" · "),
                            style = MaterialTheme.typography.bodySmall,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    Spacer(Modifier.width(12.dp))
                    Column(horizontalAlignment = Alignment.End) {
                        Text(time(t.duration), style = MaterialTheme.typography.bodyMedium)
                        Text(format(t), style = MaterialTheme.typography.labelSmall)
                    }
                }
            }
        }
    }
}
