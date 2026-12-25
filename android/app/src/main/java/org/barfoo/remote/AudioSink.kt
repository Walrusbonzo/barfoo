package org.barfoo.remote

import android.app.UiModeManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.media.AudioAttributes
import android.media.AudioDeviceInfo
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioTrack
import android.net.LocalServerSocket
import android.net.LocalSocket
import android.os.BatteryManager
import android.os.Build
import android.os.Process
import android.os.SystemClock
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.io.DataInputStream
import java.io.OutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.Collections
import java.util.UUID

/**
 * Plays for the engine, which is a program without Java, what it can't play itself: several channels
 * and bitstreams, to the HDMI device where the output is HDMI, past Android's mixer when the device can.
 * See applink.rs for how they speak.
 */
class AudioSink(private val context: Context) {
    val name = "org.barfoo.remote.sink." + UUID.randomUUID()
    private val server = LocalServerSocket(name)
    @Volatile private var closed = false

    init {
        Thread({
            while (!closed) {
                val s = try {
                    server.accept()
                } catch (e: Exception) {
                    break
                }
                // Any app can find the socket: only the engine, which runs as this app's user, may use it.
                if (closed || s.peerCredentials.uid != Process.myUid()) {
                    s.close()
                    continue
                }
                Thread({ serve(s) }, "barfoo-sink").apply { priority = Thread.MAX_PRIORITY }.start()
            }
        }, "barfoo-sinks").apply { isDaemon = true }.start()
    }

    fun close() {
        closed = true
        // Closing alone doesn't end a wait for a connection: one more does.
        runCatching { LocalSocket().use { it.connect(android.net.LocalSocketAddress(name)) } }
        runCatching { server.close() }
    }

    private fun serve(s: LocalSocket) {
        var out: Playing? = null
        try {
            s.use {
                val from = DataInputStream(s.inputStream.buffered(1 shl 17))
                val to = s.outputStream
                val head = ByteArray(5)
                var data = ByteArray(1 shl 16)
                while (true) {
                    from.readFully(head)
                    val n = ByteBuffer.wrap(head, 1, 4).order(ByteOrder.LITTLE_ENDIAN).int
                    if (n < 0 || n > 1 shl 20) return
                    if (n > data.size) data = ByteArray(n)
                    from.readFully(data, 0, n)
                    when (val op = head[0].toInt().toChar()) {
                        'C' -> json(to, Hdmi.of(context).json().also { Log.d("barfoo", "HDMI: $it") })
                        'O' -> {
                            out?.close()
                            out = null
                            json(to, try {
                                val p = Playing.open(context, JSONObject(String(data, 0, n)))
                                out = p
                                p.opened
                            } catch (e: Exception) {
                                Log.w("barfoo", "no audio output", e)
                                JSONObject().put("error", e.message ?: "Android gives no audio output")
                            })
                        }
                        else -> {
                            val p = out ?: return
                            val status = when (op) {
                                'W' -> p.write(data, n)
                                'P' -> p.pause(data[0].toInt() != 0)
                                'F' -> p.flush()
                                'D' -> p.drain()
                                else -> 0
                            }
                            val b = ByteBuffer.allocate(12).order(ByteOrder.LITTLE_ENDIAN).putInt(status).putLong(p.queued())
                            to.write(b.array())
                        }
                    }
                }
            }
        } catch (e: java.io.IOException) {
            // The engine is done with it.
        } catch (e: Exception) {
            Log.e("barfoo", "audio output", e)
        } finally {
            out?.close()
        }
    }

    private fun json(to: OutputStream, o: JSONObject) {
        val text = o.toString().toByteArray()
        to.write(ByteBuffer.allocate(4 + text.size).order(ByteOrder.LITTLE_ENDIAN).putInt(text.size).put(text).array())
    }
}

private val attributes: AudioAttributes = AudioAttributes.Builder()
    .setUsage(AudioAttributes.USAGE_MEDIA).setContentType(AudioAttributes.CONTENT_TYPE_MUSIC).build()

private fun format(rate: Int, mask: Int, encoding: Int): AudioFormat =
    AudioFormat.Builder().setSampleRate(rate).setChannelMask(mask).setEncoding(encoding).build()

/**
 * Whether Android has a way past its mixer for this. It can say from Android 10 on, but not whether that
 * worked: where the device's driver then refuses, Android uses the mixer and doesn't tell.
 */
@Suppress("DEPRECATION")
private fun direct(f: AudioFormat): Boolean =
    Build.VERSION.SDK_INT >= 29 && runCatching { AudioTrack.isDirectPlaybackSupported(f, attributes) }.getOrDefault(false)

/** A television, or a box that needs one: it says so, or has no battery. */
fun television(context: Context): Boolean =
    context.getSystemService(UiModeManager::class.java).currentModeType == Configuration.UI_MODE_TYPE_TELEVISION ||
        context.packageManager.hasSystemFeature(PackageManager.FEATURE_LEANBACK) ||
        context.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED))?.getBooleanExtra(BatteryManager.EXTRA_PRESENT, true) == false

/** The HDMI device, by what Android knows of it. */
class Hdmi private constructor(
    /** None: none that Android calls one. Some boxes don't, whose only output it is. */
    val device: AudioDeviceInfo?,
    val name: String,
    val channels: Int,
    private val codecs: List<String>,
) {
    fun json(): JSONObject = JSONObject().put("name", name).put("channels", channels).put("codecs", JSONArray(codecs))

    companion object {
        private val KINDS = listOf(AudioDeviceInfo.TYPE_HDMI, AudioDeviceInfo.TYPE_HDMI_EARC, AudioDeviceInfo.TYPE_HDMI_ARC)

        fun of(context: Context): Hdmi {
            val manager = context.getSystemService(AudioManager::class.java)
            val device = manager.getDevices(AudioManager.GET_DEVICES_OUTPUTS).filter { it.type in KINDS }.minByOrNull { KINDS.indexOf(it.type) }
            // The last word on what was plugged in, which stays to be read.
            val plug = context.registerReceiver(null, IntentFilter(AudioManager.ACTION_HDMI_AUDIO_PLUG))
                ?.takeIf { it.getIntExtra(AudioManager.EXTRA_AUDIO_PLUG_STATE, 0) == 1 }
            val counts = device?.channelCounts?.toList().orEmpty() + device?.channelMasks?.map { Integer.bitCount(it) }.orEmpty()
            val channels = maxOf(
                counts.maxOrNull() ?: 0,
                plug?.getIntExtra(AudioManager.EXTRA_MAX_CHANNEL_COUNT, 0) ?: 0,
            ).let {
                when {
                    it > 0 -> it
                    // Android names no limit: then it is for the opening to show.
                    device != null -> 8
                    else -> 2
                }
            }
            val takes = (device?.encodings?.toList().orEmpty() + plug?.getIntArrayExtra(AudioManager.EXTRA_ENCODINGS)?.toList().orEmpty()).toSet()
            val codecs = listOf(
                "ac3" to setOf(AudioFormat.ENCODING_AC3),
                "eac3" to setOf(AudioFormat.ENCODING_E_AC3, AudioFormat.ENCODING_E_AC3_JOC),
                "dts" to setOf(AudioFormat.ENCODING_DTS),
                "dtshd" to setOf(AudioFormat.ENCODING_DTS_HD, AudioFormat.ENCODING_DTS_HD_MA),
                "truehd" to setOf(AudioFormat.ENCODING_DOLBY_TRUEHD),
            ).filter { (codec, encodings) -> encodings.any { it in takes } && codec to device?.id !in refused }.map { it.first }
            return Hdmi(device, device?.productName?.toString()?.takeIf { it != Build.MODEL } ?: "", channels, codecs)
        }

        /**
         * Bitstreams that the device is said to take but Android didn't pass on to it, and the device's number,
         * which is another each time one is plugged in. They are decoded from then on.
         */
        val refused: MutableSet<Pair<String, Int?>> = Collections.synchronizedSet(mutableSetOf())

        /** Whether to offer the HDMI output: there is a device, or this is a box that needs one. */
        fun offered(context: Context): Boolean =
            of(context).device != null || television(context)
    }
}

/** An AudioTrack and what it was opened for. */
private class Playing private constructor(
    private var track: AudioTrack,
    private val make: () -> AudioTrack,
    private val frame: Int,
    val opened: JSONObject,
) {
    private var buffer = ByteBuffer.allocateDirect(1 shl 16).order(ByteOrder.nativeOrder())
    private var written = 0L
    /** The head position counts in 32 bits. */
    private var heard = 0L
    private var started = false
    private var paused = false

    fun queued(): Long {
        val now = track.playbackHeadPosition.toLong() and 0xffffffffL
        heard += (now - heard) and 0xffffffffL
        return (written - heard).coerceAtLeast(0)
    }

    private fun start() {
        track.play()
        started = true
    }

    fun write(data: ByteArray, n: Int): Int {
        if (buffer.capacity() < n) buffer = ByteBuffer.allocateDirect(n).order(ByteOrder.nativeOrder())
        buffer.clear()
        buffer.put(data, 0, n).flip()
        var again = false
        while (buffer.hasRemaining()) {
            val waits = started && !paused
            val r = track.write(buffer, buffer.remaining(), if (waits) AudioTrack.WRITE_BLOCKING else AudioTrack.WRITE_NON_BLOCKING)
            when {
                r == AudioTrack.ERROR_DEAD_OBJECT && !again -> {
                    // The device went away or changed, as when a TV is switched: once more on what is there now.
                    again = true
                    runCatching { track.release() }
                    track = runCatching(make).getOrElse { return r }
                    reset()
                }
                r < 0 -> return r
                else -> {
                    written += r / frame
                    // It begins with a full buffer, so that it doesn't run dry at once.
                    if (buffer.hasRemaining() && !waits) if (paused) return AudioTrack.ERROR_INVALID_OPERATION else start()
                }
            }
        }
        return 0
    }

    private fun reset() {
        written = 0
        heard = 0
        started = false
        paused = false
    }

    fun pause(on: Boolean): Int {
        paused = on
        if (on) track.pause() else start()
        return 0
    }

    fun flush(): Int {
        track.pause()
        track.flush()
        reset()
        return 0
    }

    fun drain(): Int {
        if (written == 0L) return 0
        if (!started) start()
        // What is written is still played after this.
        track.stop()
        val until = SystemClock.elapsedRealtime() + track.bufferSizeInFrames * 1000L / track.sampleRate + 500
        while (queued() > 0 && SystemClock.elapsedRealtime() < until) {
            Thread.sleep(10)
            // Stopped, it may go back to 0 at the end.
            if (heard > 0 && track.playbackHeadPosition == 0) break
        }
        reset()
        return 0
    }

    fun close() {
        runCatching { track.pause(); track.flush() }
        track.release()
    }

    companion object {
        /** 16 bits as they are; more in a form that holds 24, the best first. */
        private fun samples(bits: Int): List<Pair<String, Int>> {
            val whole = if (Build.VERSION.SDK_INT >= 31) listOf("s32" to AudioFormat.ENCODING_PCM_32BIT, "s24" to AudioFormat.ENCODING_PCM_24BIT_PACKED) else listOf()
            return (if (bits == 16) listOf("s16" to AudioFormat.ENCODING_PCM_16BIT) else listOf()) + whole + ("float" to AudioFormat.ENCODING_PCM_FLOAT)
        }

        private fun bytes(samples: String) = when (samples) { "s16" -> 2; "s24" -> 3; else -> 4 }

        /** Something nearer the ear than HDMI, where Android would play instead. */
        private fun elsewhere(context: Context): Boolean {
            val near = setOf(
                AudioDeviceInfo.TYPE_WIRED_HEADPHONES, AudioDeviceInfo.TYPE_WIRED_HEADSET, AudioDeviceInfo.TYPE_BLUETOOTH_A2DP,
                AudioDeviceInfo.TYPE_USB_HEADSET, AudioDeviceInfo.TYPE_USB_DEVICE, AudioDeviceInfo.TYPE_HEARING_AID, 26, // BLE headset
            )
            return context.getSystemService(AudioManager::class.java).getDevices(AudioManager.GET_DEVICES_OUTPUTS).any { it.type in near }
        }

        /**
         * The first of the ways to play that the engine names, best first, which works: past the mixer, or
         * else through it when the device has as many channels.
         */
        fun open(context: Context, o: JSONObject): Playing {
            val rate = o.getInt("rate")
            val exact = o.getBoolean("exact")
            val layouts = o.getJSONArray("layouts").let { a -> (0 until a.length()).map { a.getInt(it) } }
            val hdmi = Hdmi.of(context)
            val bitstream = if (o.isNull("bitstream")) null else o.getString("bitstream")
            val most = if (!exact && elsewhere(context)) 2 else hdmi.channels
            fun attempt(layout: Int, samples: String, encoding: Int, past: Boolean): Playing? {
                val f = format(rate, layouts[layout], encoding)
                val frame = Integer.bitCount(layouts[layout]) * bytes(samples)
                val make = { track(f, frame, o.getInt("buffer"), hdmi.device.takeIf { exact && elsewhere(context) }) }
                val t = runCatching(make).getOrNull() ?: return null
                val opened = JSONObject().put("layout", layout).put("samples", samples).put("direct", past).put("name", hdmi.name)
                Log.i("barfoo", "audio output: $rate Hz, mask 0x${layouts[layout].toString(16)}, $samples ${bitstream ?: ""}, direct $past, ${hdmi.name}")
                return Playing(t, make, frame, opened)
            }
            if (bitstream != null) {
                return attempt(0, "s16", AudioFormat.ENCODING_IEC61937, true) ?: run {
                    Hdmi.refused += bitstream to hdmi.device?.id
                    throw IllegalStateException("Android doesn't pass $bitstream on")
                }
            }
            for ((i, mask) in layouts.withIndex()) {
                val forms = samples(o.getInt("bits"))
                if (exact || Integer.bitCount(mask) > 2) {
                    forms.filter { direct(format(rate, mask, it.second)) }.forEach { (s, e) -> attempt(i, s, e, true)?.let { return it } }
                }
                if (Integer.bitCount(mask) <= maxOf(2, most)) {
                    forms.forEach { (s, e) -> attempt(i, s, e, false)?.let { return it } }
                }
            }
            throw IllegalStateException("Android does not play $rate Hz")
        }

        private fun track(f: AudioFormat, frame: Int, ms: Int, device: AudioDeviceInfo?): AudioTrack {
            val least = AudioTrack.getMinBufferSize(f.sampleRate, f.channelMask, f.encoding)
            val wanted = (f.sampleRate.toLong() * ms / 1000).toInt() * frame
            // Outputs past the mixer may refuse a long buffer.
            var last: Exception? = null
            for (size in listOf(maxOf(wanted, least), maxOf(least, 1) * 4, least).filter { it > 0 }.distinct()) {
                try {
                    val t = AudioTrack.Builder().setAudioAttributes(attributes).setAudioFormat(f)
                        .setBufferSizeInBytes(size / frame * frame).setTransferMode(AudioTrack.MODE_STREAM).build()
                    if (t.state == AudioTrack.STATE_INITIALIZED && t.sampleRate == f.sampleRate) {
                        if (device != null) t.preferredDevice = device
                        return t
                    }
                    t.release()
                } catch (e: Exception) {
                    last = e
                }
            }
            throw last ?: IllegalStateException("no audio output")
        }
    }
}
