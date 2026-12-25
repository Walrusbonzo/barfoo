package org.barfoo.remote

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.media.MediaPlayer
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.util.Log
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.util.UUID

/**
 * Plays barfoo's phone output on this phone. A foreground service, so it keeps playing with
 * the screen off or the app in the background: it holds a CPU wake lock and a
 * Wi-Fi lock while it plays.
 *
 * barfoo decides what plays. The service reads the player's state every half second (every two
 * with the screen off, and at once after telling it something), loads each new stream it names
 * for this app, follows pause, and reports its position and the end of each track, which is
 * when barfoo moves on to the next one.
 */
class PhonePlayback : Service() {
    companion object {
        private const val CHANNEL = "playback"
        private const val NOTE = 1
        private const val ACTION_TOGGLE = "org.barfoo.remote.TOGGLE"
        private const val ACTION_NEXT = "org.barfoo.remote.NEXT"
        private const val ACTION_STOP = "org.barfoo.remote.STOP"

        /** Milliseconds between looks at the player's state, by whether the screen is on. */
        private const val LOOK_ON = 500L
        private const val LOOK_OFF = 2000L

        /** Whether the service is running, for the screen to know. */
        @Volatile var running = false
            private set

        /** This installation's id: how barfoo knows which app the phone output is for. */
        fun clientId(context: Context): String {
            val prefs = context.getSharedPreferences("barfoo", Context.MODE_PRIVATE)
            return prefs.getString("client", null) ?: UUID.randomUUID().toString().also {
                prefs.edit().putString("client", it).apply()
            }
        }

        /** Start (or point at another player) the service playing for [player]. */
        fun start(context: Context, player: Player) {
            val i = Intent(context, PhonePlayback::class.java)
                .putExtra("name", player.name).putExtra("host", player.host).putExtra("port", player.port)
            context.startForegroundService(i)
        }
    }

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    private var player: Player? = null
    private var api: Api? = null
    private var loop: Job? = null
    /** Has [follow] look again without waiting. */
    private val look = Channel<Unit>(Channel.CONFLATED)
    private lateinit var me: String

    private var mp: MediaPlayer? = null
    private var stream: Stream? = null
    private var prepared = false
    /** Stream generation that has reported its end, so it is reported once. */
    private var ended = -1L
    private var title = "barfoo"
    private var artist = ""
    private var wantPaused = false

    private var wifi: WifiManager.WifiLock? = null
    /** Between tracks too, when no MediaPlayer holds one. */
    private var wake: PowerManager.WakeLock? = null
    private var focus: AudioFocusRequest? = null

    /** Headphones pulled out: pause, as every player does. */
    private val noisy = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) {
            pauseHere()
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        running = true
        me = clientId(this)
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(NotificationChannel(CHANNEL, "Playback", NotificationManager.IMPORTANCE_LOW))
        registerReceiver(noisy, IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY))
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // Must go to the foreground straight away, before anything can fail.
        goForeground()
        when (intent?.action) {
            ACTION_TOGGLE -> send { it.pause() }
            ACTION_NEXT -> send { it.next() }
            ACTION_STOP -> send { it.stop() }
            else -> {
                val host = intent?.getStringExtra("host")
                if (host != null) {
                    val p = Player(intent.getStringExtra("name") ?: host, host, intent.getIntExtra("port", DEFAULT_PORT))
                    if (p != player) {
                        player = p
                        api = Api(p)
                        loop?.cancel()
                        loop = scope.launch { follow() }
                    }
                }
            }
        }
        if (player == null) stopSelf()
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        running = false
        scope.cancel()
        release()
        runCatching { unregisterReceiver(noisy) }
        super.onDestroy()
    }

    /** Ask barfoo to do something (pause, next...), off the main thread. */
    private fun send(block: (Api) -> Unit) {
        val a = api ?: return
        scope.launch {
            runCatching { withContext(Dispatchers.IO) { block(a) } }
            look.trySend(Unit)
        }
    }

    /** Silent at once, and then in barfoo, so everything shows it. */
    private fun pauseHere() {
        val m = mp ?: return
        if (!prepared || !m.isPlaying) return
        m.pause()
        wantPaused = true
        send { it.pause() }
    }

    private suspend fun follow() {
        var lost = 0
        while (true) {
            val a = api ?: return
            val s = try {
                withContext(Dispatchers.IO) { a.status() }.also { lost = 0 }
            } catch (e: Exception) {
                if (lost == 0) Log.w("barfoo", "no answer from ${player?.host}: $e")
                // 120 tries without an answer (a minute or more): barfoo has gone, so stop.
                if (++lost >= 120) return quit()
                delay(500)
                continue
            }
            val st = s.stream
            if (s.output != "phone" || (st != null && st.client != me)) {
                Log.i("barfoo", "output is ${s.output} for ${st?.client}: stopping")
                // Another output, or another phone, has taken over.
                return quit()
            }
            if (st == null) {
                if (mp != null) release()
                showNote(s.track?.title ?: "Stopped", "Stopped")
            } else {
                wantPaused = s.state == "paused"
                if (st.gen != stream?.gen) load(a, st, s.track)
                keepUp(s)
                report(a)
            }
            val on = getSystemService(PowerManager::class.java).isInteractive
            withTimeoutOrNull(if (on) LOOK_ON else LOOK_OFF) { look.receive() }
        }
    }

    private fun quit() {
        release()
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    /** Play [st]: a seek within the same seekable stream, or a new stream. */
    private fun load(a: Api, st: Stream, track: Track?) {
        val old = stream
        title = track?.title ?: "barfoo"
        artist = listOfNotNull(track?.artist, track?.album).filter { it.isNotEmpty() }.joinToString(" · ")
        val m = mp
        if (m != null && prepared && st.seekable && old?.seekable == true && old.path == st.path) {
            stream = st
            m.seekTo((st.start * 1000).toInt())
            return
        }
        release()
        stream = st
        Log.i("barfoo", "loading ${a.streamUrl(st)} from ${st.start} s")
        acquire()
        prepared = false
        mp = MediaPlayer().apply {
            setAudioAttributes(
                AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA).setContentType(AudioAttributes.CONTENT_TYPE_MUSIC).build()
            )
            setOnPreparedListener { p ->
                if (stream?.gen != st.gen) return@setOnPreparedListener
                prepared = true
                if (st.seekable && st.start > 0) p.seekTo((st.start * 1000).toInt())
                if (!wantPaused) p.start()
            }
            setOnCompletionListener { finished(st, "ended") }
            setOnErrorListener { _, what, extra ->
                Log.w("barfoo", "can't play ${st.path}: $what/$extra")
                finished(st, "error")
                true
            }
            setDataSource(a.streamUrl(st))
            prepareAsync()
        }
    }

    /** The stream ended or failed: say so once, at once, so the next track comes quickly. */
    private fun finished(st: Stream, state: String) {
        if (ended == st.gen || stream?.gen != st.gen) return
        ended = st.gen
        val at = position()
        val a = api ?: return
        // Until barfoo has heard it, or it no longer matters: without it the next track never comes.
        scope.launch {
            while (stream?.gen == st.gen) {
                if (runCatching { withContext(Dispatchers.IO) { a.report(me, st.gen, at, state) } }.isSuccess) break
                delay(1000)
            }
            look.trySend(Unit)
        }
    }

    /** Follow barfoo's pause state, and keep the notification up to date. */
    private fun keepUp(s: Status) {
        val m = mp ?: return
        if (prepared && ended != stream?.gen) {
            if (wantPaused && m.isPlaying) m.pause()
            if (!wantPaused && !m.isPlaying) {
                acquire()
                m.start()
            }
        }
        showNote(title, artist.ifEmpty { s.info }, playing = !wantPaused)
    }

    private suspend fun report(a: Api) {
        val st = stream ?: return
        val m = mp ?: return
        if (ended == st.gen) return
        val state = when {
            !prepared -> "loading"
            m.isPlaying -> "playing"
            else -> "paused"
        }
        val at = position()
        runCatching { withContext(Dispatchers.IO) { a.report(me, st.gen, at, state) } }
    }

    /** Seconds into the track. */
    private fun position(): Double {
        val st = stream ?: return 0.0
        val m = mp ?: return st.start
        if (!prepared) return st.start
        val inStream = runCatching { m.currentPosition / 1000.0 }.getOrDefault(0.0)
        return if (st.seekable) inStream else st.start + inStream
    }

    /** Keep the CPU and Wi-Fi awake and hold audio focus while something plays. */
    private fun acquire() {
        if (wake == null) {
            wake = getSystemService(PowerManager::class.java).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "barfoo:playback").apply {
                setReferenceCounted(false)
                acquire()
            }
        }
        if (wifi == null) {
            val wm = applicationContext.getSystemService(WifiManager::class.java)
            @Suppress("DEPRECATION")
            wifi = wm.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "barfoo:playback").apply {
                setReferenceCounted(false)
                acquire()
            }
        }
        if (focus == null) {
            val am = getSystemService(AudioManager::class.java)
            val req = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
                .setAudioAttributes(AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA).build())
                .setOnAudioFocusChangeListener { change ->
                    // A call or another player.
                    if (change == AudioManager.AUDIOFOCUS_LOSS || change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT) pauseHere()
                    // Lost for good: to be asked for again when playing goes on.
                    if (change == AudioManager.AUDIOFOCUS_LOSS) focus = null
                }
                .build()
            am.requestAudioFocus(req)
            focus = req
        }
    }

    private fun release() {
        mp?.release()
        mp = null
        prepared = false
        stream = null
        wifi?.release()
        wifi = null
        wake?.release()
        wake = null
        focus?.let { getSystemService(AudioManager::class.java).abandonAudioFocusRequest(it) }
        focus = null
    }

    private fun action(action: String, code: Int): PendingIntent =
        PendingIntent.getService(this, code, Intent(this, PhonePlayback::class.java).setAction(action), PendingIntent.FLAG_IMMUTABLE)

    private fun note(title: String, text: String, playing: Boolean = false): Notification {
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP), PendingIntent.FLAG_IMMUTABLE,
        )
        val b = Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.ic_media_play)
            .setContentTitle(title)
            .setContentText(text)
            .setContentIntent(open)
            .setOngoing(true)
            .setCategory(Notification.CATEGORY_TRANSPORT)
            .setVisibility(Notification.VISIBILITY_PUBLIC)
        if (stream != null) {
            b.addAction(Notification.Action.Builder(null, if (playing) "Pause" else "Play", action(ACTION_TOGGLE, 1)).build())
            b.addAction(Notification.Action.Builder(null, "Next", action(ACTION_NEXT, 2)).build())
        }
        b.addAction(Notification.Action.Builder(null, "Stop", action(ACTION_STOP, 3)).build())
        return b.build()
    }

    private var shown: Triple<String, String, Boolean>? = null

    private fun showNote(title: String, text: String, playing: Boolean = false) {
        val now = Triple(title, text, playing && stream != null)
        if (now == shown) return
        shown = now
        getSystemService(NotificationManager::class.java).notify(NOTE, note(title, text, playing))
    }

    private fun goForeground() {
        shown = null
        val n = note(title, "Playing on this phone")
        if (Build.VERSION.SDK_INT >= 29) {
            startForeground(NOTE, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
        } else {
            startForeground(NOTE, n)
        }
    }
}
