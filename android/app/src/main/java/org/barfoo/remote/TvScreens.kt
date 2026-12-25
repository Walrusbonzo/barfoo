package org.barfoo.remote

import android.content.Context
import android.os.Build
import android.os.Environment
import android.os.storage.StorageManager
import android.view.KeyEvent
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import java.io.File

/** A folder or file, or something to do with the folder that is open. */
private class Place(val label: String, val bold: Boolean = false, val inside: String? = null, val ok: () -> Unit)

/** Folders to walk through with a remote: OK or right opens one, left or Back goes up, to the folder that was left. */
@Composable
private fun Folders(title: String, hint: String, path: String, places: List<Place>?, note: String?, failed: Boolean, open: (String) -> Unit, up: () -> Unit) {
    val focus = remember { FocusRequester() }
    /** The row that was marked in each folder, by its name alone: the engine may write a path another way than it was given. */
    val marks = remember { mutableStateMapOf<String, Int>() }
    val name = path.trimEnd('/').substringAfterLast('/')
    val count = places?.size ?: 0
    fun at() = (marks[name] ?: 0).coerceIn(0, (count - 1).coerceAtLeast(0))
    BackHandler(onBack = up)
    LaunchedEffect(Unit) { focus.requestFocus() }
    Column(Modifier.fillMaxSize()) {
        Text(title, Modifier.padding(bottom = 6.dp), style = MaterialTheme.typography.titleLarge, maxLines = 1, overflow = TextOverflow.Ellipsis)
        HorizontalDivider()
        Box(Modifier.weight(1f).fillMaxWidth()) {
            if (places == null && !failed) Text("Reading…", Modifier.align(Alignment.Center), color = MaterialTheme.colorScheme.onSurfaceVariant)
            else if (count == 0 && !failed) Text("Nothing here.", Modifier.align(Alignment.Center), color = MaterialTheme.colorScheme.onSurfaceVariant)
            TvList(
                count, { at() }, { marks[name] = it }, focus, Modifier.fillMaxSize(),
                ok = { places?.getOrNull(it)?.ok?.invoke() },
                side = { if (it < 0) up() else places?.getOrNull(at())?.inside?.let(open) },
            ) { i, on ->
                val p = places!![i]
                Text(
                    p.label, Modifier.padding(horizontal = 10.dp), fontWeight = if (p.bold) FontWeight.Medium else FontWeight.Normal, maxLines = 1,
                    overflow = TextOverflow.Ellipsis, color = if (on) MaterialTheme.colorScheme.onPrimary else MaterialTheme.colorScheme.onSurface,
                )
            }
        }
        HorizontalDivider()
        Text(
            note ?: hint, Modifier.padding(top = 6.dp), maxLines = 2,
            color = if (failed) MaterialTheme.colorScheme.error else if (note != null) PlayingColor else MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/** Adding music to the playlist, with a remote. It stays open, for more. */
@Composable
fun TvBrowser(remote: Remote, close: () -> Unit) {
    var path by remember { mutableStateOf("") }
    var folder by remember { mutableStateOf<Folder?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    var note by remember { mutableStateOf<String?>(null) }
    val playlist = remote.playlists.firstOrNull { it.id == remote.selected }
    // The folder that was open before one that couldn't be read.
    var before by remember { mutableStateOf("") }
    LaunchedEffect(path) {
        folder = null
        error = null
        note = null
        try {
            folder = remote.browse(path)
            before = path
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            error = e.message ?: "Could not read the folder"
        }
    }
    fun add(name: String, what: String) {
        if (playlist == null) return
        remote.act { it.add(playlist.id, listOf(what)) }
        note = "Adding $name to ${playlist.name}"
    }
    val f = folder
    val name = path.trimEnd('/').substringAfterLast('/')
    val places = f?.let {
        (if (path.isNotEmpty() && playlist != null) listOf(Place("＋ Add all of this folder", true) { add(name, path) }) else listOf()) +
            f.dirs.map { d -> Place("▸ ${d.name}", true, d.path) { path = d.path } } +
            f.files.map { x -> Place(x.name) { add(x.name, x.path) } }
    }
    Folders(
        if (path.isEmpty()) "Add music to ${playlist?.name ?: "a playlist"}" else name,
        if (path.isEmpty() && f?.dirs?.isEmpty() == true) "There are no music sources yet: add some in Menu > Settings > Music sources."
        else "OK opens a folder or adds a file. Left or Back goes up.",
        path, places, error ?: note, error != null, open = { path = it },
        up = {
            val parent = f?.parent
            when {
                f == null && path != before -> path = before
                parent == null -> close()
                else -> path = parent
            }
        },
    )
}

/** A folder on this device, by its path: for devices without a picker of their own. Null when none is chosen. */
@Composable
fun FolderPicker(done: (String?) -> Unit) {
    val context = LocalContext.current
    val roots = remember { volumes(context) }
    var dir by remember { mutableStateOf<File?>(null) }
    var inside by remember { mutableStateOf<List<File>?>(null) }
    LaunchedEffect(dir) {
        inside = null
        val d = dir ?: return@LaunchedEffect
        inside = withContext(Dispatchers.IO) { d.listFiles { x -> x.isDirectory && !x.name.startsWith(".") }?.sortedBy { it.name.lowercase() } ?: listOf() }
    }
    val d = dir
    val places = if (d == null) roots.map { (name, file) -> Place("▸ $name", true, file.path) { dir = file } }
    else inside?.let { found ->
        listOf(Place("✓ Use this folder", true) { done(d.path) }) + found.map { x -> Place("▸ ${x.name}", true, x.path) { dir = x } }
    }
    Folders(
        d?.path ?: "Choose a folder on this device", "OK opens a folder; then choose Use this folder. Left or Back goes up.", d?.path ?: "", places, null, false,
        open = { dir = File(it) }, up = { if (d == null) done(null) else dir = if (roots.any { it.second == d }) null else d.parentFile },
    )
}

/** The device's storage and what is plugged into it, with the names Android gives them. */
private fun volumes(context: Context): List<Pair<String, File>> {
    val own = "Internal storage" to Environment.getExternalStorageDirectory()
    val manager = context.getSystemService(StorageManager::class.java)
    val others = manager.storageVolumes.filter { !it.isPrimary }.mapNotNull { v ->
        val at = if (Build.VERSION.SDK_INT >= 30) v.directory else v.uuid?.let { File("/storage/$it") }
        at?.let { v.getDescription(context) to it }
    }
    return listOf(own) + others
}

/** Search with a remote: the words above, what they find below, in the columns of the main screen. */
@Composable
fun TvSearch(remote: Remote, close: () -> Unit) {
    val prefs = LocalContext.current.getSharedPreferences("barfoo", Context.MODE_PRIVATE)
    var all by remember { mutableStateOf(prefs.getBoolean("search.all", false)) }
    var results by remember { mutableStateOf<Results?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    var mark by remember { mutableStateOf(0) }
    val playlist = remote.selected
    val query = remote.query
    val names = remote.playlists.associate { it.id to it.name }
    val words = remember { FocusRequester() }
    val list = remember { FocusRequester() }
    val where = remember { FocusRequester() }
    val keyboard = LocalSoftwareKeyboardController.current
    val hits = results?.hits ?: listOf()
    BackHandler(onBack = close)
    LaunchedEffect(Unit) {
        words.requestFocus()
        delay(100)
        keyboard?.show()
    }
    LaunchedEffect(query, all, playlist) {
        mark = 0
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
    fun toResults() {
        keyboard?.hide()
        if (hits.isNotEmpty()) list.requestFocus()
    }
    Column(Modifier.fillMaxSize()) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            OutlinedTextField(
                value = query, onValueChange = { remote.query = it }, placeholder = { Text("Artist, title, album, year…") }, singleLine = true,
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search), keyboardActions = KeyboardActions(onSearch = { toResults() }),
                modifier = Modifier.weight(1f).focusRequester(words).onPreviewKeyEvent { e ->
                    val k = e.nativeKeyEvent
                    when {
                        k.keyCode == KeyEvent.KEYCODE_DPAD_DOWN -> { if (k.action == KeyEvent.ACTION_DOWN) toResults(); true }
                        // (The keyboard, while it is there, takes the arrows itself.)
                        k.keyCode == KeyEvent.KEYCODE_DPAD_RIGHT -> { if (k.action == KeyEvent.ACTION_DOWN) where.requestFocus(); true }
                        k.keyCode == KeyEvent.KEYCODE_DPAD_CENTER -> { if (k.action == KeyEvent.ACTION_UP) keyboard?.show(); true }
                        else -> false
                    }
                },
            )
            TvButton({ all = !all; prefs.edit().putBoolean("search.all", all).apply() }, Modifier.focusRequester(where)) { Text(if (all) "In all playlists" else "In this playlist") }
        }
        Text(
            when {
                error != null -> error!!
                query.isBlank() -> "Every word must match. artist:name, album:name or year:1973 look in one field; -word leaves matches out."
                results == null -> ""
                results!!.count == 0 -> "No matches"
                results!!.count > hits.size -> "${results!!.count} matches, first ${hits.size}. OK plays one."
                else -> "${results!!.count} ${if (results!!.count == 1) "match" else "matches"}. OK plays one."
            },
            Modifier.padding(vertical = 6.dp), color = if (error != null) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
        )
        HorizontalDivider()
        TvList(
            hits.size, { mark.coerceIn(0, (hits.size - 1).coerceAtLeast(0)) }, { mark = it }, list, Modifier.weight(1f).fillMaxWidth(),
            ok = { i ->
                hits.getOrNull(i)?.let { h ->
                    remote.rows[h.playlist] = h.index
                    remote.act { it.play(h.playlist, h.index) }
                    close()
                }
            },
            up = { words.requestFocus() },
        ) { i, on ->
            val h = hits[i]
            val color = if (on) MaterialTheme.colorScheme.onPrimary else MaterialTheme.colorScheme.onSurface
            fields.forEach { f ->
                // Where it is, in place of the format, when they are from everywhere.
                Cell(f, if (all && f.title == "Format") names[h.playlist] ?: "" else f.text(h.track), color, FontWeight.Normal)
            }
        }
    }
}
