package org.barfoo.remote

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

/** The connection to one player and everything the screens show about it. */
class Remote(private val scope: CoroutineScope, private val foreground: () -> Boolean) {
    var player by mutableStateOf<Player?>(null)
        private set
    var status by mutableStateOf<Status?>(null)
        private set
    var playlists by mutableStateOf(listOf<Playlist>())
        private set
    var selected by mutableStateOf<Long?>(null)
        private set
    var tracks by mutableStateOf(listOf<Track>())
        private set
    var message by mutableStateOf<String?>(null)
    /** The search box's text, kept while the search screen is closed. */
    var query by mutableStateOf("")
    /** Goes up each time the playing track changes, so the list can scroll to it. */
    var follow by mutableStateOf(0L)
        private set

    /** The playing track's cover, if it has one. */
    var cover by mutableStateOf<ImageBitmap?>(null)
        private set
    private var covered: Long? = null

    /** On a television, kept while another screen is open: the row that is marked in each playlist, and the playlist and row last followed. */
    val rows = mutableStateMapOf<Long, Int>()
    var row: Pair<Long, Int>? = null

    private var api: Api? = null
    private var poll: Job? = null
    /**
     * Refreshes run one at a time, each connection with its own lock, so a refresh still
     * waiting on a player that was left doesn't hold up the next one.
     */
    private var refreshing = Mutex()
    private var rev = -1L
    /** The playing playlist and track last followed. */
    private var followed: Pair<Long, Long>? = null

    fun connect(p: Player) {
        disconnect()
        val a = Api(p)
        api = a
        refreshing = Mutex()
        player = p
        message = null
        poll = scope.launch {
            var failures = 0
            while (true) {
                if (foreground()) {
                    try {
                        refresh(a)
                        if (failures >= 3) message = null
                        failures = 0
                    } catch (e: Exception) {
                        failures++
                        if (failures >= 3 && api === a) message = "No answer from ${p.name}: ${e.message}"
                    }
                }
                delay(1000)
            }
        }
    }

    fun disconnect() {
        poll?.cancel()
        poll = null
        api = null
        player = null
        status = null
        playlists = listOf()
        tracks = listOf()
        selected = null
        rev = -1
        followed = null
        cover = null
        covered = null
        rows.clear()
        row = null
    }

    /**
     * Read the player's state, and its playlists and the selected one's tracks when they have
     * changed. Nothing read is kept once [api] is another player's or none, and the tracks
     * only while their playlist is still the one selected.
     */
    private suspend fun refresh(a: Api): Unit = refreshing.withLock {
        if (api !== a) return
        val s = withContext(Dispatchers.IO) { a.status() }
        if (api !== a) return
        status = s
        val track = s.track?.id
        if (track != covered) {
            covered = track
            showCover(a, track)
        }
        // Follow playback: a new track brings its playlist up and the list to it.
        val playing = if (s.playlist != null && s.track != null) s.playlist to s.track.id else null
        val moved = playing != null && playing != followed
        followed = playing ?: followed
        if (moved && selected != s.playlist) {
            selected = s.playlist
            rev = -1
        }
        if (s.rev != rev) {
            val lists = withContext(Dispatchers.IO) { a.playlists() }
            if (api !== a) return
            playlists = lists
            val sel = selected?.takeIf { id -> lists.any { it.id == id } } ?: s.playlist ?: lists.firstOrNull()?.id
            selected = sel
            val rows = if (sel == null) listOf() else withContext(Dispatchers.IO) { a.tracks(sel) }
            if (api !== a) return
            // Another tab chosen meanwhile: select() has set rev to -1, and its refresh loads that one.
            if (selected == sel) {
                tracks = rows
                rev = s.rev
            }
        }
        if (moved) follow++
    }

    /** The last one stays until this one is there, as they are often the same. */
    private fun showCover(a: Api, track: Long?) {
        scope.launch {
            val found = if (track == null) null else withContext(Dispatchers.IO) { runCatching { a.cover(track)?.let { picture(it) } }.getOrNull() }
            if (api === a && covered == track) cover = found?.asImageBitmap()
        }
    }

    fun select(playlist: Long) {
        selected = playlist
        rev = -1
        act {}
    }

    /** Send something to the player, then refresh straight away. */
    fun act(block: (Api) -> Unit) {
        val a = api ?: return
        scope.launch {
            try {
                withContext(Dispatchers.IO) { block(a) }
                refresh(a)
                if (api === a) message = null
            } catch (e: Exception) {
                if (api === a) message = e.message ?: "Request failed"
            }
        }
    }

    /** The app is on screen. */
    val visible: Boolean get() = foreground()

    suspend fun <T> call(block: (Api) -> T): T {
        val a = api ?: throw IllegalStateException("Not connected")
        return withContext(Dispatchers.IO) { block(a) }
    }

    suspend fun search(query: String, playlist: Long?): Results {
        val a = api ?: throw IllegalStateException("Not connected")
        return withContext(Dispatchers.IO) { a.search(query, playlist) }
    }

    suspend fun browse(path: String): Folder {
        val a = api ?: throw IllegalStateException("Not connected")
        return withContext(Dispatchers.IO) { a.browse(path) }
    }
}
