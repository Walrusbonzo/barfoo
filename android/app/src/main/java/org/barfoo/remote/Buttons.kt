package org.barfoo.remote

import android.app.Notification
import android.app.PendingIntent
import android.content.Intent
import android.media.MediaMetadata
import android.media.session.MediaSession
import android.media.session.PlaybackState
import android.graphics.Bitmap
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import org.json.JSONObject
import java.util.concurrent.Executors

/**
 * Player mode's media session: the play, pause and skip buttons of a remote, a keyboard or headphones come here,
 * with the app off the screen too, and Android shows what plays. The engine says what that is. [changed]: it has.
 */
class Buttons(private val service: EngineService, private val changed: () -> Unit) {
    companion object {
        const val PREVIOUS = "org.barfoo.remote.PREVIOUS"
        const val TOGGLE = "org.barfoo.remote.TOGGLE"
        const val NEXT = "org.barfoo.remote.NEXT"
    }

    private val api = Api(Engine.player)
    /** One after the other, as they were pressed. */
    private val calls = Executors.newSingleThreadExecutor()
    private var track = false
    private var paused = false
    private val main = Handler(Looper.getMainLooper())
    /** The track that the cover is, or will be, of. */
    private var covered: Long? = null
    private var cover: Bitmap? = null
    private var closed = false
    /** What played last, to begin again with after a stop. */
    private var last: Pair<Long, Int>? = null
    var title: String? = null
        private set
    var artist: String? = null
        private set

    private val session = MediaSession(service, "barfoo").apply {
        setCallback(object : MediaSession.Callback() {
            override fun onPlay() = play()
            override fun onPause() { if (track && !paused) call { pause() } }
            override fun onSkipToNext() = call { next() }
            override fun onSkipToPrevious() = call { prev() }
            override fun onStop() = call { stop() }
            override fun onSeekTo(pos: Long) = call { seek(pos / 1000.0) }
        })
    }

    init {
        playing("{}")
        session.isActive = true
    }

    private fun call(what: Api.() -> Unit) {
        calls.execute { runCatching { api.what() } }
    }

    private fun play() {
        val again = last
        if (track) {
            if (paused) call { pause() }
        } else if (again != null) call { play(again.first, again.second) }
    }

    /** One of the notification's buttons. */
    fun press(action: String) = when (action) {
        PREVIOUS -> call { prev() }
        NEXT -> call { next() }
        else -> if (track && !paused) call { pause() } else play()
    }

    /** What the engine says that it plays: nothing, when there is no track in it. */
    fun playing(json: String) {
        val o = runCatching { JSONObject(json) }.getOrNull() ?: return
        val t = o.optJSONObject("track")
        track = t != null
        paused = o.optBoolean("paused")
        title = t?.getString("title")
        artist = t?.let { listOf(it.getString("artist"), it.getString("album")).filter { s -> s.isNotEmpty() }.joinToString(" · ") }
        if (t != null) {
            if (!o.isNull("index")) last = o.getLong("playlist") to o.getInt("index")
            val id = t.getLong("id")
            if (id != covered) {
                covered = id
                calls.execute {
                    val found = runCatching { api.cover(id)?.let { picture(it) } }.getOrNull()
                    main.post { if (covered == id && !closed) { cover = found; describe(t); changed() } }
                }
            }
            describe(t)
        }
        val state = if (!track) PlaybackState.STATE_STOPPED else if (paused) PlaybackState.STATE_PAUSED else PlaybackState.STATE_PLAYING
        session.setPlaybackState(
            PlaybackState.Builder()
                .setActions(
                    PlaybackState.ACTION_PLAY or PlaybackState.ACTION_PAUSE or PlaybackState.ACTION_PLAY_PAUSE or PlaybackState.ACTION_STOP or
                        PlaybackState.ACTION_SKIP_TO_NEXT or PlaybackState.ACTION_SKIP_TO_PREVIOUS or PlaybackState.ACTION_SEEK_TO,
                )
                .setState(state, (o.optDouble("position", 0.0) * 1000).toLong(), if (track && !paused) 1f else 0f, SystemClock.elapsedRealtime())
                .build(),
        )
        if (session.isActive) changed()
    }

    private fun describe(t: JSONObject) = session.setMetadata(
        MediaMetadata.Builder()
            .putString(MediaMetadata.METADATA_KEY_TITLE, t.getString("title"))
            .putString(MediaMetadata.METADATA_KEY_ARTIST, t.getString("artist"))
            .putString(MediaMetadata.METADATA_KEY_ALBUM, t.getString("album"))
            .putLong(MediaMetadata.METADATA_KEY_DURATION, (t.getDouble("duration") * 1000).toLong())
            .apply { cover?.let { putBitmap(MediaMetadata.METADATA_KEY_ALBUM_ART, it) } }
            .build(),
    )

    /** Puts the buttons and the session on the notification, while something plays. */
    fun show(note: Notification.Builder) {
        if (!track) return
        fun action(icon: Int, label: String, what: String, code: Int) = note.addAction(
            Notification.Action.Builder(
                android.graphics.drawable.Icon.createWithResource("android", icon), label,
                PendingIntent.getService(service, code, Intent(service, EngineService::class.java).setAction(what), PendingIntent.FLAG_IMMUTABLE),
            ).build(),
        )
        action(android.R.drawable.ic_media_previous, "Previous", PREVIOUS, 2)
        if (paused) action(android.R.drawable.ic_media_play, "Play", TOGGLE, 3) else action(android.R.drawable.ic_media_pause, "Pause", TOGGLE, 3)
        action(android.R.drawable.ic_media_next, "Next", NEXT, 4)
        cover?.let { note.setLargeIcon(it) }
        note.setStyle(Notification.MediaStyle().setMediaSession(session.sessionToken).setShowActionsInCompactView(0, 1, 2))
    }

    fun close() {
        closed = true
        session.isActive = false
        session.release()
        calls.shutdown()
    }
}
