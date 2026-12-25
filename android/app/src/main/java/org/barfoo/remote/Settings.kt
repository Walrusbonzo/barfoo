package org.barfoo.remote

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.launch

/**
 * Player mode's settings: the DLNA devices to play to (each with its format test), and the
 * ways to Music sources and ISO Track Loading.
 */
@Composable
fun SettingsScreen(remote: Remote, sources: () -> Unit, iso: () -> Unit, test: (Device) -> Unit, close: () -> Unit) {
    val scope = rememberCoroutineScope()
    var searching by remember { mutableStateOf(false) }
    var note by remember { mutableStateOf<String?>(null) }
    val devices = remote.status?.devices.orEmpty().filter { it.id.isNotEmpty() }
    BackHandler(onBack = close)
    Column(Modifier.fillMaxSize().padding(16.dp).verticalScroll(rememberScrollState())) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text("Settings", style = MaterialTheme.typography.headlineSmall, modifier = Modifier.weight(1f))
            PlainButton(onClick = close, modifier = Modifier.begin()) { Text("Done") }
        }
        Spacer(Modifier.size(12.dp))

        Text("DLNA devices", style = MaterialTheme.typography.titleMedium)
        Text(
            "Renderers on the network to play to, each offered in the outputs list. Test formats finds out what one plays.",
            style = MaterialTheme.typography.bodySmall,
        )
        Spacer(Modifier.size(8.dp))
        if (devices.isEmpty()) {
            Text("None found yet.", Modifier.padding(vertical = 8.dp))
        }
        devices.forEach { d ->
            Row(Modifier.fillMaxWidth().padding(vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(d.name, Modifier.weight(1f), maxLines = 1, overflow = TextOverflow.Ellipsis)
                PlainButton(onClick = { test(d) }) { Text("Test formats") }
                PlainButton(onClick = {
                    scope.launch {
                        note = runCatching { remote.call { it.dlnaForget(d) } }.exceptionOrNull()?.message
                    }
                }) { Text("Forget") }
            }
            HorizontalDivider()
        }
        Spacer(Modifier.size(8.dp))
        Row(verticalAlignment = Alignment.CenterVertically) {
            MainButton(enabled = !searching, onClick = {
                searching = true
                note = null
                scope.launch {
                    note = try {
                        val f = remote.call { it.dlnaSearch() }
                        when {
                            f.names.isEmpty() -> "No DLNA renderer answered. Are they switched on and on this network?"
                            f.new == 0 -> "Found ${f.names.joinToString()}: no new devices."
                            else -> "Found ${f.names.joinToString()}: ${f.new} new, now in the outputs list."
                        }
                    } catch (e: Exception) {
                        "Search failed: ${e.message}"
                    }
                    searching = false
                }
            }) { Text("Find DLNA devices") }
            if (searching) {
                Spacer(Modifier.width(12.dp))
                CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                Spacer(Modifier.width(8.dp))
                Text("Searching…")
            }
        }
        note?.let { Text(it, Modifier.padding(top = 8.dp), style = MaterialTheme.typography.bodySmall) }

        Spacer(Modifier.size(24.dp))
        HorizontalDivider()
        val context = LocalContext.current
        var atmos by remember { mutableStateOf(Engine.atmos(context)) }
        var choosing by remember { mutableStateOf(false) }
        Column(Modifier.fillMaxWidth().padding(vertical = 4.dp)) {
            Box {
                PlainButton(onClick = { choosing = true }) {
                    Text("Dolby Atmos: " + (Engine.atmosLayouts.find { it.first == atmos } ?: Engine.atmosLayouts[0]).second, style = MaterialTheme.typography.titleMedium)
                }
                DropdownMenu(expanded = choosing, onDismissRequest = { choosing = false }) {
                    Engine.atmosLayouts.forEach { (layout, label) ->
                        DropdownMenuItem(text = { Text(label) }, onClick = {
                            choosing = false
                            atmos = layout
                            Engine.saveAtmos(context, layout)
                        })
                    }
                }
            }
            Text("What Atmos in TrueHD is rendered for, from the next track: headphones, or the speakers there are. A bitstream sent over HDMI leaves Atmos to the amp either way.", Modifier.padding(start = 12.dp), style = MaterialTheme.typography.bodySmall)
        }
        HorizontalDivider()
        listOf(
            Triple("Music sources…", "SMB and NFS shares, and folders on this device", sources),
            Triple("ISO Track Loading…", "Which versions of SACD, DVD-Audio and Blu-ray discs are added", iso),
        ).forEach { (label, about, open) ->
            Column(Modifier.fillMaxWidth().padding(vertical = 4.dp)) {
                PlainButton(onClick = open) { Text(label, style = MaterialTheme.typography.titleMedium) }
                Text(about, Modifier.padding(start = 12.dp), style = MaterialTheme.typography.bodySmall)
            }
            HorizontalDivider()
        }
    }
}

/**
 * ISO Track Loading, as in barfoo's window on Linux: which version of a disc is loaded when it
 * is added to a playlist. Changes are saved at once and apply to discs added from then on.
 */
@Composable
fun IsoScreen(remote: Remote, close: () -> Unit) {
    val scope = rememberCoroutineScope()
    var prefs by remember { mutableStateOf<IsoPrefs?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    LaunchedEffect(Unit) {
        try {
            prefs = remote.call { it.iso() }
        } catch (e: Exception) {
            error = e.message
        }
    }
    fun save(p: IsoPrefs) {
        prefs = p
        scope.launch {
            try {
                prefs = remote.call { it.setIso(p) }
                error = null
            } catch (e: Exception) {
                error = "Not saved: ${e.message}"
            }
        }
    }
    BackHandler(onBack = close)
    Column(Modifier.fillMaxSize().padding(16.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text("ISO Track Loading", style = MaterialTheme.typography.headlineSmall, modifier = Modifier.weight(1f))
            PlainButton(onClick = close, modifier = Modifier.begin()) { Text("Done") }
        }
        Text(
            "Which version of an SACD, DVD-Audio or Blu-ray disc is loaded when it is added to a playlist: the " +
                "format highest in the list that the disc has. Discs already in a playlist stay as they are.",
            style = MaterialTheme.typography.bodySmall,
        )
        error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        val p = prefs ?: return@Column
        // The whole row ticks, not only the box.
        Row(Modifier.fillMaxWidth().toggleable(p.all, role = Role.Checkbox) { save(p.copy(all = it)) }, verticalAlignment = Alignment.CenterVertically) {
            Checkbox(p.all, null, Modifier.padding(end = 8.dp))
            Column {
                Text("Load all tracks")
                Text(
                    "Every version on a disc (every SACD area, DVD-Audio title and Blu-ray audio stream); the lists aren't used.",
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }
        Row(
            Modifier.fillMaxWidth().toggleable(p.both, enabled = !p.all, role = Role.Checkbox) { save(p.copy(both = it)) },
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Checkbox(p.both, null, Modifier.padding(end = 8.dp), enabled = !p.all)
            Column {
                Text("Multi-channel and Stereo")
                Text(
                    "Load the top multi-channel format and the top stereo format. Off: only the top multi-channel " +
                        "format (a disc with no multi-channel version still gets its stereo one).",
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }
        Spacer(Modifier.size(8.dp))
        // Loading both kinds: one list of every format, stereo ones after the multi-channel ones
        // until moved.
        if (p.both) {
            Ranking("Multi-channel and stereo", p.order, !p.all, Modifier.weight(1f)) { save(p.copy(order = it)) }
        } else {
            Ranking("Multi-channel", p.multi, !p.all, Modifier.weight(1f)) { save(p.copy(multi = it)) }
        }
    }
}

/** A list of formats, best first, each with buttons to move it up or down. */
@Composable
private fun Ranking(title: String, items: List<String>, enabled: Boolean, modifier: Modifier, change: (List<String>) -> Unit) {
    fun move(i: Int, by: Int) {
        val j = i + by
        if (j !in items.indices) return
        change(items.toMutableList().also { it.add(j, it.removeAt(i)) })
    }
    Column(modifier) {
        Text(title, style = MaterialTheme.typography.titleMedium)
        if (items.isEmpty()) Text("No formats seen yet", style = MaterialTheme.typography.bodySmall)
        LazyColumn {
            itemsIndexed(items, key = { _, l -> l }) { i, label ->
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Text("${i + 1}.", Modifier.width(32.dp), style = MaterialTheme.typography.bodySmall)
                    Text(label, Modifier.weight(1f), maxLines = 1, overflow = TextOverflow.Ellipsis)
                    // A button that goes off under a remote would lose it.
                    val tv = LocalTv.current
                    LineButton(onClick = { move(i, -1) }, enabled = enabled && (tv || i > 0)) { Text("↑") }
                    Spacer(Modifier.width(4.dp))
                    LineButton(onClick = { move(i, 1) }, enabled = enabled && (tv || i < items.size - 1)) { Text("↓") }
                }
            }
        }
    }
}
