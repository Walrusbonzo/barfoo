package org.barfoo.remote

import android.view.KeyEvent
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.focusable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsFocusedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.key.onKeyEvent
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import kotlinx.coroutines.delay

/** A column of the track table: its share of the width, and what it shows. */
internal class Field(val title: String, val share: Float, val end: Boolean = false, val text: (Track) -> String)

internal val fields = listOf(
    Field("Artist", 19f) { it.artist },
    Field("Album", 23f) { it.album },
    Field("No.", 5f, true) { it.number },
    Field("Title", 27f) { it.title },
    Field("Length", 8f, true) { time(it.duration) },
    Field("Format", 18f) { short(it) },
)

/** "FLAC 24/96 6 ch" */
private fun short(t: Track): String {
    val khz = if (t.rate % 1000 == 0) "${t.rate / 1000}" else "%.1f".format(t.rate / 1000.0)
    return "${t.codec} ${if (t.bits > 0) "${t.bits}/" else ""}$khz ${t.channels} ch"
}

/** A line of a menu. [tick]: it is the one in use. */
private class Choice(val label: String, val tick: Boolean = false, val choose: () -> Unit)

internal fun isOk(code: Int) = code == KeyEvent.KEYCODE_DPAD_CENTER || code == KeyEvent.KEYCODE_ENTER || code == KeyEvent.KEYCODE_NUMPAD_ENTER

/**
 * The player on a television, to be used with a remote: tabs above, tracks in columns, what plays below.
 *
 * The list takes the arrows itself: up and down move along the tracks, left and right through the
 * playlists. Above it are the buttons, below it the bar with the position. OK plays; held, or the menu button,
 * opens a menu with everything there is, so that nothing needs a long way.
 */
@Composable
fun TvScreen(
    remote: Remote, local: Boolean, browse: () -> Unit, search: () -> Unit, test: () -> Unit, settings: () -> Unit,
    changeMode: () -> Unit, phone: () -> Unit,
) {
    val context = LocalContext.current
    val status = remote.status
    val selected = remote.selected
    val tracks = remote.tracks
    val stopped = status == null || status.state == "stopped"
    val rows = remote.rows
    // Asked again at every press: they may come faster than the screen is drawn.
    fun now() = (rows[remote.selected] ?: 0).coerceIn(0, (remote.tracks.size - 1).coerceAtLeast(0))
    val row = now()
    var menu by remember { mutableStateOf<Pair<String, List<Choice>>?>(null) }
    // 1 = new playlist, 2 = rename playlist
    var naming by remember { mutableStateOf(0) }
    val list = remember { FocusRequester() }
    val top = remember { FocusRequester() }
    val bar = remember { FocusRequester() }
    var listed by remember { mutableStateOf(false) }
    /** The menu's choice was the bar below. */
    var toBar by remember { mutableStateOf(false) }

    fun go(to: Int) {
        val pl = remote.selected
        if (pl != null && remote.tracks.isNotEmpty()) rows[pl] = to.coerceIn(0, remote.tracks.size - 1)
    }
    fun playlist(step: Int) {
        val at = remote.playlists.indexOfFirst { it.id == remote.selected }
        remote.playlists.getOrNull(at + step)?.let { remote.select(it.id) }
    }
    fun play(i: Int) {
        val pl = remote.selected ?: return
        val s = remote.status
        // On the track that plays: a pause.
        if (s != null && s.state != "stopped" && s.playlist == pl && remote.tracks.getOrNull(i)?.id == s.track?.id) remote.act { it.pause() }
        else if (i in remote.tracks.indices) remote.act { it.play(pl, i) }
    }
    fun toggle() {
        if (!stopped) remote.act { it.pause() } else play(now())
    }
    fun ask(question: String, action: () -> Unit) {
        menu = question to listOf(Choice("No") {}, Choice("Yes", choose = action))
    }
    fun chooseOutput() {
        menu = "Output" to outputs(remote, local, context).map { Choice(it.label, it.current, it.choose) }
    }
    fun shuffle() {
        val on = status?.shuffle != true
        remote.act { it.shuffle(on) }
    }
    fun openMenu() {
        val t = remote.tracks.getOrNull(now())
        val pl = remote.selected
        val name = remote.playlists.firstOrNull { it.id == pl }?.name ?: ""
        menu = (t?.title ?: name) to listOfNotNull(
            if (!stopped) Choice("Playing controls") { toBar = true } else null,
            Choice("Search…", choose = search),
            if (pl != null) Choice("Add music…", choose = browse) else null,
            Choice("Shuffle", status?.shuffle == true) { shuffle() },
            Choice("Output: ${outputName(status, false)}…") { chooseOutput() },
            if (status?.gain != null) Choice("ReplayGain: ${gainModes.find { it.first == status.gain }?.second}…") {
                menu = "ReplayGain, on the System output" to gainModes.map { (key, label, _) -> Choice(label, status.gain == key) { remote.act { it.gain(key) } } }
            } else null,
            if (t != null && pl != null) Choice("Remove this track") {
                ask("Remove \"${t.title}\" from the playlist?") { remote.act { it.remove(pl, listOf(t.id)) } }
            } else null,
            Choice("New playlist…") { naming = 1 },
            if (pl != null) Choice("Rename playlist…") { naming = 2 } else null,
            if (pl != null) Choice("Clear playlist…") { ask("Remove every track from \"$name\"?") { remote.act { it.clear(pl) } } } else null,
            if (pl != null) Choice("Delete playlist…") { ask("Delete the playlist \"$name\"?") { remote.act { it.delete(pl) } } } else null,
            if (local) Choice("Settings…", choose = settings) else Choice("Test formats…", choose = test),
            if (local) Choice("Change mode…", choose = changeMode) else Choice("Disconnect") { remote.disconnect() },
            Choice("Phone interface", choose = phone),
        )
    }

    LaunchedEffect(Unit) { list.requestFocus() }
    // After a menu or a name the list goes on, unless the menu led elsewhere.
    LaunchedEffect(menu == null && naming == 0) {
        if (menu == null && naming == 0) {
            delay(50)
            runCatching { if (toBar) bar.requestFocus() else if (!listed) list.requestFocus() }
            toBar = false
        }
    }
    // A new track: to it, if the remote was on the one before or the playlist has just come up.
    LaunchedEffect(remote.follow) {
        val s = remote.status ?: return@LaunchedEffect
        val i = s.index ?: return@LaunchedEffect
        val pl = s.playlist ?: return@LaunchedEffect
        val before = remote.row
        if (before?.first != pl || before.second == rows[pl] || rows[pl] == null) rows[pl] = i
        remote.row = pl to i
    }
    val here = status?.index?.takeIf { !stopped }
    BackHandler(enabled = !listed || (here != null && (status?.playlist != selected || row != here)) || !local) {
        when {
            !listed -> list.requestFocus()
            here != null && status?.playlist != selected -> { rows[status!!.playlist!!] = here; remote.select(status.playlist!!) }
            here != null && row != here -> go(here)
            else -> remote.disconnect()
        }
    }

    Column(
        Modifier.fillMaxSize().onPreviewKeyEvent { e ->
            // The remote's own buttons, wherever it is. (Off the screen they go to the media session.)
            val k = e.nativeKeyEvent
            val does: (() -> Unit)? = when (k.keyCode) {
                KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE, KeyEvent.KEYCODE_HEADSETHOOK -> { { toggle() } }
                KeyEvent.KEYCODE_MEDIA_PLAY -> { { if (status?.state != "playing") toggle() } }
                KeyEvent.KEYCODE_MEDIA_PAUSE -> { { if (status?.state == "playing") toggle() } }
                KeyEvent.KEYCODE_MEDIA_STOP -> { { remote.act { it.stop() } } }
                KeyEvent.KEYCODE_MEDIA_NEXT -> { { remote.act { it.next() } } }
                KeyEvent.KEYCODE_MEDIA_PREVIOUS -> { { remote.act { it.prev() } } }
                KeyEvent.KEYCODE_MEDIA_FAST_FORWARD -> { { status?.let { s -> remote.act { it.seek(minOf(s.position + 10, s.duration)) } } } }
                KeyEvent.KEYCODE_MEDIA_REWIND -> { { status?.let { s -> remote.act { it.seek(maxOf(s.position - 10, 0.0)) } } } }
                KeyEvent.KEYCODE_MENU -> { { openMenu() } }
                KeyEvent.KEYCODE_SEARCH -> { { search() } }
                else -> null
            }
            if (does != null && k.action == KeyEvent.ACTION_DOWN && k.repeatCount == 0) does()
            does != null
        },
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            val tabs = rememberLazyListState()
            val at = remote.playlists.indexOfFirst { it.id == selected }
            LaunchedEffect(at) { if (at >= 0) tabs.animateScrollToItem((at - 1).coerceAtLeast(0)) }
            LazyRow(Modifier.weight(1f), state = tabs) {
                itemsIndexed(remote.playlists, key = { _, p -> p.id }) { i, p ->
                    Column(Modifier.padding(end = 20.dp).width(androidx.compose.foundation.layout.IntrinsicSize.Max)) {
                        Text(
                            p.name, maxLines = 1, style = MaterialTheme.typography.titleMedium,
                            color = if (i == at) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        Box(Modifier.padding(top = 2.dp).fillMaxWidth().height(3.dp).background(if (i == at) MaterialTheme.colorScheme.primary else Color.Transparent))
                    }
                }
            }
            TvButton({ shuffle() }, Modifier.focusRequester(top)) { Text("Shuffle: " + if (status?.shuffle == true) "on" else "off") }
            TvButton({ chooseOutput() }) { Text(outputName(status, false), Modifier.widthIn(max = 160.dp), maxLines = 1, overflow = TextOverflow.Ellipsis) }
            TvButton(search) { Text("Search") }
            TvButton({ openMenu() }) { Text("Menu") }
        }
        Row(Modifier.fillMaxWidth().padding(top = 10.dp, bottom = 4.dp)) {
            fields.forEach { Cell(it, it.title, MaterialTheme.colorScheme.onSurfaceVariant, FontWeight.Normal) }
        }
        HorizontalDivider()

        Box(Modifier.weight(1f).fillMaxWidth()) {
            if (tracks.isEmpty() && status != null) {
                Text(
                    "This playlist is empty. Hold OK for the menu, and choose Add music.",
                    Modifier.align(Alignment.Center), color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            TvList(
                tracks.size, { now() }, { go(it) }, list, Modifier.fillMaxSize().onFocusChanged { listed = it.isFocused },
                ok = { play(it) }, hold = { openMenu() }, side = { playlist(it) }, up = { top.requestFocus() }, down = { bar.requestFocus() },
                key = { tracks[it].id },
            ) { i, on ->
                val t = tracks[i]
                val playing = !stopped && t.id == status?.track?.id && status.playlist == selected
                val color = when {
                    on -> MaterialTheme.colorScheme.onPrimary
                    playing -> PlayingColor
                    else -> MaterialTheme.colorScheme.onSurface
                }
                fields.forEach { f ->
                    val text = f.text(t)
                    Cell(f, if (playing && f.title == "Title") "▶ $text" else text, color, if (playing) FontWeight.Bold else FontWeight.Normal)
                }
            }
        }

        HorizontalDivider()
        (remote.message ?: status?.error?.takeIf { it.isNotEmpty() } ?: if (status?.testing == true) "A format test is running: see Menu" else null)?.let {
            Text(it, Modifier.padding(top = 6.dp), color = MaterialTheme.colorScheme.error, maxLines = 2)
        }
        TvPlaying(remote, bar, up = { list.requestFocus() }, toggle = { toggle() })
    }

    menu?.let { (title, choices) -> TvMenu(title, choices) { menu = null } }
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
}

/**
 * A list for a remote. It has the focus as a whole and moves a mark on its rows, faster when a button is held:
 * [at] says where that is, asked again at every press, as they may come faster than the screen is drawn. [side] is
 * left (-1) or right (1); [up] and [down] go on from the first and the last row.
 */
@Composable
internal fun TvList(
    count: Int, at: () -> Int, go: (Int) -> Unit, focus: FocusRequester, modifier: Modifier = Modifier, ok: (Int) -> Unit,
    hold: ((Int) -> Unit)? = null, side: (Int) -> Unit = {}, up: () -> Unit = {}, down: () -> Unit = {}, key: ((Int) -> Any)? = null,
    row: @Composable RowScope.(Int, Boolean) -> Unit,
) {
    val state = rememberLazyListState()
    val marked = at()
    var focused by remember { mutableStateOf(false) }
    // OK does its work when it is let go, unless it was held for the menu.
    var held by remember { mutableStateOf(false) }
    var pressed by remember { mutableStateOf(false) }
    // The handlers outlive a drawing: they need what is there now.
    val rows by rememberUpdatedState(count)
    fun move(to: Int) {
        if (rows > 0) go(to.coerceIn(0, rows - 1))
    }
    // Keep the row in sight, with a few around it.
    LaunchedEffect(marked, count) {
        if (count == 0) return@LaunchedEffect
        val seen = state.layoutInfo.visibleItemsInfo
        val (first, last) = (seen.firstOrNull()?.index ?: 0) to (seen.lastOrNull()?.index ?: 0)
        val fit = (last - first).coerceAtLeast(1)
        val room = minOf(2, fit / 3)
        if (marked < first + room) state.scrollToItem((marked - room).coerceAtLeast(0))
        else if (marked > last - 1 - room) state.scrollToItem((marked + room + 2 - fit).coerceAtLeast(0))
    }
    LazyColumn(
        modifier.focusRequester(focus).onFocusChanged { focused = it.isFocused }
            .onKeyEvent { e ->
                val k = e.nativeKeyEvent
                val press = k.action == KeyEvent.ACTION_DOWN
                val step = when { k.repeatCount > 60 -> 20; k.repeatCount > 25 -> 5; else -> 1 }
                when {
                    isOk(k.keyCode) -> {
                        if (press && k.repeatCount == 0) { pressed = true; held = false }
                        else if (press && pressed && !held && hold != null) { held = true; hold(at()) }
                        else if (!press && pressed) { pressed = false; if (!held && rows > 0) ok(at()) }
                        true
                    }
                    !press -> false
                    k.keyCode == KeyEvent.KEYCODE_DPAD_UP -> { if (at() > 0) move(at() - step) else if (k.repeatCount == 0) up(); true }
                    k.keyCode == KeyEvent.KEYCODE_DPAD_DOWN -> { if (at() < rows - 1) move(at() + step) else if (k.repeatCount == 0) down(); true }
                    k.keyCode == KeyEvent.KEYCODE_DPAD_LEFT -> { if (k.repeatCount == 0) side(-1); true }
                    k.keyCode == KeyEvent.KEYCODE_DPAD_RIGHT -> { if (k.repeatCount == 0) side(1); true }
                    k.keyCode == KeyEvent.KEYCODE_PAGE_UP || k.keyCode == KeyEvent.KEYCODE_CHANNEL_UP -> { move(at() - 10); true }
                    k.keyCode == KeyEvent.KEYCODE_PAGE_DOWN || k.keyCode == KeyEvent.KEYCODE_CHANNEL_DOWN -> { move(at() + 10); true }
                    else -> false
                }
            }
            .focusable(),
        state = state,
    ) {
        items(count, key) { i ->
            val on = i == marked
            Row(
                Modifier.fillMaxWidth().height(32.dp)
                    .background(if (on) (if (focused) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.surfaceVariant) else Color.Transparent, RoundedCornerShape(4.dp))
                    // For a mouse or a touch screen: not to be reached with the arrows.
                    .pointerInput(i) { detectTapGestures { move(i); ok(i) } },
                verticalAlignment = Alignment.CenterVertically,
            ) { row(i, on && focused) }
        }
    }
}

/** The playing track's colour: lighter than the row that the remote is on, on the same dark ground. */
internal val PlayingColor = Color(0xFF9DB8FF)

@Composable
internal fun RowScope.Cell(f: Field, text: String, color: Color, weight: FontWeight) = Text(
    text, Modifier.weight(f.share).padding(horizontal = 6.dp), color = color, fontWeight = weight, maxLines = 1,
    overflow = TextOverflow.Ellipsis, textAlign = if (f.end) TextAlign.End else TextAlign.Start, style = MaterialTheme.typography.bodyMedium,
)

/** Filled while the remote is on it, which must be seen from across a room. */
@Composable
internal fun TvButton(onClick: () -> Unit, modifier: Modifier = Modifier, content: @Composable () -> Unit) {
    val source = remember { MutableInteractionSource() }
    val focused by source.collectIsFocusedAsState()
    Box(
        modifier.padding(start = 6.dp).clip(RoundedCornerShape(6.dp))
            .background(if (focused) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.surfaceVariant)
            .clickable(source, null, onClick = onClick).padding(horizontal = 14.dp, vertical = 7.dp),
        contentAlignment = Alignment.Center,
    ) {
        CompositionLocalProvider(LocalContentColor provides if (focused) MaterialTheme.colorScheme.onPrimary else MaterialTheme.colorScheme.onSurface, content)
    }
}

/** What plays, and where it is. With the remote on it, left and right go back and forth in the track, and OK pauses. */
@Composable
private fun TvPlaying(remote: Remote, focus: FocusRequester, up: () -> Unit, toggle: () -> Unit) {
    val status = remote.status
    val track = status?.track
    val stopped = status == null || status.state == "stopped"
    val duration = status?.duration ?: 0.0
    var focused by remember { mutableStateOf(false) }
    // Where the arrows have gone, until they rest.
    var target by remember { mutableStateOf<Double?>(null) }
    LaunchedEffect(target) {
        val to = target ?: return@LaunchedEffect
        delay(400)
        remote.act { it.seek(to) }
        // The position shown stays until the player's own is the new one.
        delay(1200)
        target = null
    }
    val position = target ?: status?.position ?: 0.0
    // As high without a cover.
    Row(Modifier.fillMaxWidth().padding(top = 6.dp).height(72.dp), verticalAlignment = Alignment.CenterVertically) {
        remote.cover?.takeIf { !stopped }?.let {
            Image(it, null, Modifier.padding(end = 14.dp).size(72.dp).clip(RoundedCornerShape(4.dp)), contentScale = ContentScale.Fit)
        }
        Column(
            Modifier.weight(1f).focusRequester(focus).onFocusChanged { focused = it.isFocused }
                .onKeyEvent { e ->
                    val k = e.nativeKeyEvent
                    val down = k.action == KeyEvent.ACTION_DOWN
                    fun seek(by: Int) {
                        val step = by * (if (k.repeatCount > 20) 30 else if (k.repeatCount > 5) 10 else 5)
                        if (!stopped) target = ((target ?: remote.status?.position ?: 0.0) + step).coerceIn(0.0, (duration - 1).coerceAtLeast(0.0))
                    }
                    when {
                        isOk(k.keyCode) -> { if (down && k.repeatCount == 0) toggle(); true }
                        !down -> false
                        k.keyCode == KeyEvent.KEYCODE_DPAD_LEFT -> { seek(-1); true }
                        k.keyCode == KeyEvent.KEYCODE_DPAD_RIGHT -> { seek(1); true }
                        k.keyCode == KeyEvent.KEYCODE_DPAD_UP -> { up(); true }
                        k.keyCode == KeyEvent.KEYCODE_DPAD_DOWN -> true
                        else -> false
                    }
                }
                .focusable(),
        ) {
            Row(verticalAlignment = Alignment.Bottom) {
                Text(
                    (if (status?.state == "paused") "Paused: " else "") + (track?.title ?: "Stopped"),
                    Modifier.weight(1f, fill = false), style = MaterialTheme.typography.titleLarge, maxLines = 1, overflow = TextOverflow.Ellipsis,
                )
                Text(
                    if (track == null) "" else listOf(track.artist, track.album, track.year).filter { it.isNotEmpty() }.joinToString(" · "),
                    Modifier.weight(1f, fill = false).padding(start = 14.dp, bottom = 2.dp), color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1, overflow = TextOverflow.Ellipsis,
                )
            }
            // As thick as it gets, so that nothing moves.
            Box(
                Modifier.fillMaxWidth().padding(vertical = if (focused) 3.dp else 6.dp).height(if (focused) 10.dp else 4.dp)
                    .clip(RoundedCornerShape(5.dp)).background(MaterialTheme.colorScheme.surfaceVariant),
            ) {
                val part = if (duration > 0) (position / duration).toFloat().coerceIn(0f, 1f) else 0f
                Box(Modifier.fillMaxWidth(part).fillMaxHeight().background(if (focused) PlayingColor else MaterialTheme.colorScheme.primary))
            }
            Row {
                Text(time(position), style = MaterialTheme.typography.bodyMedium)
                Text(
                    if (focused && !stopped) "◀ ▶ move in the track, OK ${if (status?.state == "paused") "plays" else "pauses"}" else if (stopped) "" else status?.info ?: "",
                    Modifier.weight(1f).padding(horizontal = 14.dp), textAlign = TextAlign.Center, maxLines = 1, overflow = TextOverflow.Ellipsis,
                    style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Text(time(duration), style = MaterialTheme.typography.bodyMedium)
            }
        }
    }
}

/** A menu in the middle of the screen, begun on the choice in use, or the first. */
@Composable
private fun TvMenu(title: String, choices: List<Choice>, close: () -> Unit) {
    // The button that opened it is still down: it is not for the menu.
    var fresh by remember(choices) { mutableStateOf(false) }
    val first = remember(choices) { FocusRequester() }
    val start = choices.indexOfFirst { it.tick }.let { if (title == "Output" || title.startsWith("ReplayGain")) it.coerceAtLeast(0) else 0 }
    Dialog(onDismissRequest = close) {
        Surface(shape = RoundedCornerShape(12.dp), color = MaterialTheme.colorScheme.surfaceVariant) {
            Column(
                Modifier.width(420.dp).padding(16.dp).onPreviewKeyEvent { e ->
                    val k = e.nativeKeyEvent
                    if (k.action == KeyEvent.ACTION_DOWN && k.repeatCount == 0) fresh = true
                    !fresh
                },
            ) {
                Text(title, Modifier.padding(start = 12.dp, bottom = 8.dp), style = MaterialTheme.typography.titleMedium, maxLines = 2, overflow = TextOverflow.Ellipsis)
                val state = rememberLazyListState(maxOf(start - 3, 0))
                LazyColumn(Modifier.heightIn(max = 400.dp), state = state, verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    itemsIndexed(choices) { i, c ->
                        val source = remember { MutableInteractionSource() }
                        val focused by source.collectIsFocusedAsState()
                        Row(
                            Modifier.fillMaxWidth().then(if (i == start) Modifier.focusRequester(first) else Modifier).clip(RoundedCornerShape(6.dp))
                                .background(if (focused) MaterialTheme.colorScheme.primary else Color.Transparent)
                                .clickable(source, null) { close(); c.choose() }.padding(horizontal = 12.dp, vertical = 9.dp),
                        ) {
                            val color = if (focused) MaterialTheme.colorScheme.onPrimary else MaterialTheme.colorScheme.onSurface
                            Text(c.label, Modifier.weight(1f), color = color, maxLines = 1, overflow = TextOverflow.Ellipsis)
                            if (c.tick) Text("✓", color = color)
                        }
                    }
                }
            }
        }
        LaunchedEffect(choices) { delay(50); runCatching { first.requestFocus() } }
    }
}
