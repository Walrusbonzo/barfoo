package org.barfoo.remote

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.util.Log
import java.io.File

/**
 * Player mode: barfoo itself, running on this device. The engine is the same program as on
 * Linux (`barfoo daemon`), built for Android and installed with the app as libbarfoo.so. It
 * answers only on this device (127.0.0.1), and the app's screens drive it as they drive a
 * barfoo on a PC.
 */
object Engine {
    val player = Player("This device", "127.0.0.1", DEFAULT_PORT)

    /** The engine's home folder: its settings and playlists live under it. */
    fun home(context: Context) = context.filesDir

    private fun configFile(context: Context) = File(home(context), ".config/barfoo/config")

    /**
     * Where music comes from: library folders, local, `smb://server/share/folder` or
     * `nfs://server/export/folder`; logins for SMB shares; and the NFS exports (`//server/export`),
     * which tell barfoo where an export ends in a path.
     */
    data class Sources(val folders: List<String>, val logins: List<Login>, val exports: List<String> = listOf())

    /** A share's login, as barfoo's settings keep it. */
    data class Login(val share: String, val user: String, val password: String)

    fun sources(context: Context): Sources {
        val lines = configFile(context).takeIf { it.exists() }?.readLines() ?: listOf()
        // Each value from its first character after the '=' to the end of the line as written.
        fun values(key: String) = lines.mapNotNull { l ->
            val (k, v) = l.split('=', limit = 2).takeIf { it.size == 2 } ?: return@mapNotNull null
            if (k.trim().equals(key, ignoreCase = true) && !l.trimStart().startsWith("#")) v.trimStart() else null
        }
        // A login ends in its password, which may be empty or end in a space: split as written,
        // before anything is trimmed from the end.
        val logins = values("smb_login").mapNotNull { v ->
            val f = v.split(" | ", limit = 3)
            if (f.size == 3) Login(f[0], f[1], f[2]) else null
        }
        return Sources(values("library").map { it.trimEnd() }, logins, values("nfs_export").map { it.trimEnd() })
    }

    /**
     * Save the sources into barfoo's settings file, keeping every other setting in it, and
     * have the engine read them again. It keeps running, so an add or playback carries on;
     * only when it doesn't answer is it restarted.
     */
    fun saveSources(context: Context, s: Sources) {
        // Nothing typed may start a line of its own.
        fun clean(v: String) = v.replace(Regex("[\\r\\n]"), " ")
        replace(
            context, setOf("library", "smb_login", "nfs_export"),
            s.folders.map { "library = ${clean(it)}" } +
                s.logins.map { "smb_login = ${clean(it.share)} | ${clean(it.user)} | ${clean(it.password)}" } +
                s.exports.map { "nfs_export = ${clean(it)}" },
        )
    }

    private fun prefs(context: Context) = context.getSharedPreferences("barfoo", Context.MODE_PRIVATE)

    /** Whether this device's output last chosen is HDMI, not the System one. */
    fun hdmi(context: Context) = prefs(context).getBoolean("hdmi", false)

    fun saveHdmi(context: Context, on: Boolean) = prefs(context).edit().putBoolean("hdmi", on).apply()

    /** What Dolby Atmos is rendered for, by the names in barfoo's settings and as shown; "" is off. */
    val atmosLayouts = listOf(
        "" to "Off", "headphones" to "Headphones", "2.0" to "Stereo", "5.1" to "5.1", "7.1" to "7.1",
        "5.1.2" to "5.1.2", "5.1.4" to "5.1.4", "7.1.2" to "7.1.2", "7.1.4" to "7.1.4",
    )

    fun atmos(context: Context): String =
        (configFile(context).takeIf { it.exists() }?.readLines() ?: listOf())
            .lastOrNull { it.substringBefore('=').trim().equals("atmos", ignoreCase = true) }
            ?.substringAfter('=', "")?.trim() ?: ""

    fun saveAtmos(context: Context, layout: String) =
        replace(context, setOf("atmos"), if (layout.isEmpty()) listOf() else listOf("atmos = $layout"))

    /** Put lines in the place of those with these keys, and have the engine read the settings again. */
    private fun replace(context: Context, keys: Set<String>, lines: List<String>) {
        val f = configFile(context)
        f.parentFile?.mkdirs()
        val kept = (if (f.exists()) f.readLines() else listOf()).filter { it.substringBefore('=').trim().lowercase() !in keys }
        val text = (kept + lines).joinToString("") { it + "\n" }
        val tmp = File(f.path + ".tmp")
        tmp.writeText(text)
        tmp.renameTo(f)
        if (EngineService.running) {
            val app = context.applicationContext
            Thread {
                val reloaded = runCatching {
                    val c = java.net.URL("${player.base}/reload").openConnection() as java.net.HttpURLConnection
                    c.requestMethod = "POST"
                    c.connectTimeout = 2000
                    c.readTimeout = 5000
                    c.doOutput = true
                    c.outputStream.use { it.write("{}".toByteArray()) }
                    val ok = c.responseCode == 200
                    c.disconnect()
                    ok
                }.getOrDefault(false)
                if (!reloaded) restart(app)
            }.start()
        }
    }

    fun start(context: Context) {
        context.startForegroundService(Intent(context, EngineService::class.java))
    }

    fun restart(context: Context) {
        context.startForegroundService(Intent(context, EngineService::class.java).setAction(EngineService.ACTION_RESTART))
    }

    fun stop(context: Context) {
        context.stopService(Intent(context, EngineService::class.java))
    }
}

/**
 * Keeps the engine running, with the screen off too, while Player mode is in use. The device is
 * kept awake only while the engine has something to do (playing, adding, testing formats),
 * which it says in its output.
 */
class EngineService : Service() {
    companion object {
        private const val CHANNEL = "engine"
        private const val NOTE = 2
        const val ACTION_RESTART = "org.barfoo.remote.RESTART"
        private const val ACTION_QUIT = "org.barfoo.remote.QUIT"
        /** How long the device stays awake once the engine has nothing to do. */
        private const val LINGER = 30_000L

        @Volatile var running = false
            private set
    }

    private var process: Process? = null
    /** Plays what the engine can't by itself. */
    private var sink: AudioSink? = null
    private var buttons: Buttons? = null
    private var wake: PowerManager.WakeLock? = null
    private var wifi: WifiManager.WifiLock? = null
    /** DLNA renderers answer a search on the network's multicast address. */
    private var multicast: WifiManager.MulticastLock? = null
    private val main = Handler(Looper.getMainLooper())
    private val relaunch = Runnable { launch() }
    private val letSleep = Runnable {
        wake?.takeIf { it.isHeld }?.release()
        wifi?.takeIf { it.isHeld }?.release()
    }
    /** When the engine last started, and how many times in a row it has stopped within a minute of starting. */
    private var started = 0L
    private var quick = 0

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        running = true
        buttons = Buttons(this) { if (running) goForeground() }
        sink = runCatching { AudioSink(applicationContext) }.onFailure { Log.e("barfoo", "no HDMI output", it) }.getOrNull()
        getSystemService(NotificationManager::class.java)
            .createNotificationChannel(NotificationChannel(CHANNEL, "Player", NotificationManager.IMPORTANCE_LOW))
        // Shares are read over Wi-Fi while the screen is off.
        wake = getSystemService(PowerManager::class.java).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "barfoo:engine").apply { setReferenceCounted(false) }
        @Suppress("DEPRECATION")
        wifi = (applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager)
            .createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "barfoo:engine").apply { setReferenceCounted(false) }
        multicast = (applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager)
            .createMulticastLock("barfoo:dlna").apply { setReferenceCounted(false); acquire() }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        goForeground()
        when (intent?.action) {
            ACTION_QUIT -> { stopSelf(); return START_NOT_STICKY }
            Buttons.PREVIOUS, Buttons.TOGGLE, Buttons.NEXT -> { buttons?.press(intent.action!!); return START_NOT_STICKY }
            ACTION_RESTART -> { kill(); launch() }
            else -> if (process?.isAlive != true) launch()
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        running = false
        kill()
        sink?.close()
        buttons?.close()
        main.removeCallbacks(letSleep)
        wake?.takeIf { it.isHeld }?.release()
        wifi?.takeIf { it.isHeld }?.release()
        multicast?.takeIf { it.isHeld }?.release()
        super.onDestroy()
    }

    /** Keep the device awake while the engine is [busy], and for a while after. */
    private fun stayAwake(busy: Boolean) {
        main.removeCallbacks(letSleep)
        if (busy) {
            wake?.acquire()
            wifi?.acquire()
        } else {
            main.postDelayed(letSleep, LINGER)
        }
    }

    private fun launch() {
        main.removeCallbacks(relaunch)
        // Until the engine has started and says otherwise.
        stayAwake(true)
        val lib = applicationInfo.nativeLibraryDir
        val home = Engine.home(this)
        val pb = ProcessBuilder("$lib/libbarfoo.so", "daemon").directory(home).redirectErrorStream(true)
        pb.environment().apply {
            put("HOME", home.path)
            put("LD_LIBRARY_PATH", lib)
            put("TMPDIR", cacheDir.path)
            put("BARFOO_LISTEN", "127.0.0.1")
            sink?.let { put("BARFOO_SINK", it.name) }
            // Start on this device's own output, the one last chosen; the amp is one tap away in the outputs list.
            put("BARFOO_OUTPUT", if (Engine.hdmi(this@EngineService) && Hdmi.offered(this@EngineService)) "hdmi" else "pipewire")
        }
        val p = try {
            pb.start()
        } catch (e: Exception) {
            Log.e("barfoo", "engine did not start", e)
            stopSelf()
            return
        }
        process = p
        started = SystemClock.elapsedRealtime()
        // The engine's messages go to the system log (adb logcat -s barfoo).
        Thread {
            runCatching {
                p.inputStream.bufferedReader().forEachLine { line ->
                    when {
                        line.startsWith("barfoo: now ") -> main.post { if (process === p) buttons?.playing(line.removePrefix("barfoo: now ")) }
                        line == "barfoo: busy" -> main.post { if (process === p) stayAwake(true) }
                        line == "barfoo: idle" -> main.post { if (process === p) stayAwake(false) }
                        else -> Log.i("barfoo", line)
                    }
                }
            }
        }.apply { isDaemon = true }.start()
        // An engine that stops by itself (a crash, or Android ending it) is started again. One
        // this service stops is no longer [process] when this runs, so it stays stopped.
        Thread {
            val code = runCatching { p.waitFor() }.getOrNull() ?: return@Thread
            main.post { if (process === p) stopped(code) }
        }.apply { isDaemon = true }.start()
    }

    /**
     * The engine stopped by itself: start it again, after a pause that doubles each time it
     * stops within a minute of starting. After five such stops in a row the service gives up.
     */
    private fun stopped(code: Int) {
        process = null
        val ran = SystemClock.elapsedRealtime() - started
        quick = if (ran < 60_000) quick + 1 else 0
        Log.w("barfoo", "engine stopped (exit $code) after ${ran / 1000} s")
        if (quick >= 5) {
            Log.e("barfoo", "engine keeps stopping: giving up")
            stopSelf()
        } else {
            main.postDelayed(relaunch, 1000L shl quick)
        }
    }

    private fun kill() {
        main.removeCallbacks(relaunch)
        buttons?.playing("{}")
        process?.let { p ->
            p.destroy()
            runCatching { p.waitFor(2, java.util.concurrent.TimeUnit.SECONDS) }
            if (p.isAlive) p.destroyForcibly()
        }
        process = null
    }

    private fun goForeground() {
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val quit = PendingIntent.getService(
            this, 1, Intent(this, EngineService::class.java).setAction(ACTION_QUIT), PendingIntent.FLAG_IMMUTABLE,
        )
        val note = Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.ic_media_play)
            .setContentTitle(buttons?.title ?: "barfoo player")
            .setContentText(buttons?.artist ?: "barfoo is running on this device")
            .setContentIntent(open)
            .setOngoing(true)
            .apply { buttons?.show(this) }
            .addAction(Notification.Action.Builder(null, "Quit", quit).build())
            .build()
        if (Build.VERSION.SDK_INT >= 29) {
            startForeground(NOTE, note, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
        } else {
            startForeground(NOTE, note)
        }
    }
}
