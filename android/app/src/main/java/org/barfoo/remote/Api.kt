package org.barfoo.remote

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import org.json.JSONArray
import org.json.JSONObject
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL

const val DEFAULT_PORT = 8974

/** A barfoo instance on the network. */
data class Player(val name: String, val host: String, val port: Int) {
    val base: String get() = "http://${if (host.contains(':')) "[$host]" else host}:$port/api"
}

data class Track(
    val id: Long, val title: String, val artist: String, val album: String, val number: String,
    val year: String, val duration: Double, val codec: String, val rate: Int, val bits: Int,
    val channels: Int,
)

data class Playlist(val id: Long, val name: String)

/** What barfoo's phone output wants played: the stream at [path] on [port], for app [client]. */
data class Stream(
    val client: String, val gen: Long, val port: Int, val path: String, val start: Double,
    /** The app may seek inside it itself; otherwise it begins at [start] seconds into the track. */
    val seekable: Boolean,
    val quality: String,
)

/** A DLNA device, by the name the user gave it in barfoo. */
data class Device(val id: String, val name: String)

data class Status(
    val name: String, val state: String, val playlist: Long?, val index: Int?, val track: Track?,
    val position: Double, val duration: Double, val info: String, val output: String,
    val shuffle: Boolean, val rev: Long, val error: String,
    /** ReplayGain: "off", "track", "album" or "auto"; null from a barfoo too old to say. */
    val gain: String?,
    /** The amp's volume (0-100) and mute, when the output is the DLNA amp and it answered. */
    val volume: Int?, val muted: Boolean?,
    /** Set while the output is a phone and something is playing. */
    val stream: Stream?,
    /** A format test is running. */
    val testing: Boolean,
    val devices: List<Device>,
    /** The DLNA device in use, or that would be, when known. */
    val device: Device?,
)

data class TestResult(val label: String, val result: String)

/** The format test as barfoo last had it; [question] numbers the one being asked. */
data class FormatTest(
    val stage: String, val running: Boolean, val device: String, val surveyed: Int, val n: Int, val total: Int,
    val label: String, val sending: String, val file: String, val question: Long, val summary: String,
    /** Why this is tried, when that needs saying. */
    val note: String,
    val results: List<TestResult>,
)

data class Hit(val playlist: Long, val index: Int, val track: Track)

/** Search results: at most a few hundred hits, and how many matched in all. */
data class Results(val count: Int, val hits: List<Hit>)

data class Entry(val name: String, val path: String)

data class Folder(val path: String, val parent: String?, val dirs: List<Entry>, val files: List<Entry>)

/**
 * ISO Track Loading: which versions of a disc are added. [all] lists every version; otherwise
 * the top format of [multi] the disc has, and with [both] the top one of [stereo] too.
 */
data class IsoPrefs(
    val all: Boolean, val both: Boolean, val multi: List<String>, val stereo: List<String>,
    /** Both lists as one (stereo after multi-channel unless rearranged), shown when [both] is set. */
    val order: List<String> = multi + stereo,
)

/** A DLNA search: the names of the renderers that answered, and how many were new. */
data class DlnaFound(val names: List<String>, val new: Int)

private fun track(o: JSONObject) = Track(
    o.getLong("id"), o.getString("title"), o.getString("artist"), o.getString("album"),
    o.getString("track"), o.getString("year"), o.getDouble("duration"), o.getString("codec"),
    o.getInt("rate"), o.getInt("bits"), o.getInt("channels"),
)

private fun <T> JSONArray.map(f: (JSONObject) -> T): List<T> = (0 until length()).map { f(getJSONObject(it)) }

private fun entries(a: JSONArray) = a.map { Entry(it.getString("name"), it.getString("path")) }

/** A picture no larger than it needs to be: at least [size] pixels a side, where it has them. */
fun picture(data: ByteArray, size: Int = 400): Bitmap? = runCatching {
    val o = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeByteArray(data, 0, data.size, o)
    var by = 1
    while (minOf(o.outWidth, o.outHeight) / (by * 2) >= size) by *= 2
    BitmapFactory.decodeByteArray(data, 0, data.size, BitmapFactory.Options().apply { inSampleSize = by })
}.getOrNull()

/** Blocking calls to barfoo's remote-control API; run them off the main thread. */
class Api(private val player: Player) {
    private fun call(method: String, path: String, body: JSONObject? = null): String {
        val c = URL("${player.base}/$path").openConnection() as HttpURLConnection
        try {
            c.connectTimeout = 3000
            c.readTimeout = 10000
            c.requestMethod = method
            if (method == "POST") {
                c.doOutput = true
                c.setRequestProperty("Content-Type", "application/json")
                c.outputStream.use { it.write((body ?: JSONObject()).toString().toByteArray()) }
            }
            val code = c.responseCode
            val ok = code in 200..299
            val text = (if (ok) c.inputStream else c.errorStream)?.bufferedReader()?.use { it.readText() } ?: ""
            if (!ok) {
                throw IOException(runCatching { JSONObject(text).getString("error") }.getOrDefault("HTTP $code"))
            }
            return text
        } finally {
            c.disconnect()
        }
    }

    private fun post(path: String, vararg fields: Pair<String, Any>) {
        val body = JSONObject()
        fields.forEach { (k, v) -> body.put(k, v) }
        call("POST", path, body)
    }

    fun status(): Status {
        val o = JSONObject(call("GET", "state"))
        val devices = o.optJSONArray("devices")?.map { Device(it.getString("id"), it.getString("name")) } ?: listOf()
        return Status(
            o.getString("name"), o.getString("state"),
            if (o.isNull("playlist")) null else o.getLong("playlist"),
            if (o.isNull("index")) null else o.getInt("index"),
            if (o.isNull("track")) null else track(o.getJSONObject("track")),
            o.getDouble("position"), o.getDouble("duration"), o.getString("info"),
            o.getString("output"), o.getBoolean("shuffle"), o.getLong("rev"), o.getString("error"),
            if (o.isNull("gain")) null else o.getString("gain"),
            if (o.isNull("volume")) null else o.optInt("volume"),
            if (o.isNull("muted")) null else o.optBoolean("muted"),
            o.optJSONObject("stream")?.let {
                Stream(
                    it.getString("client"), it.getLong("gen"), it.getInt("port"), it.getString("path"),
                    it.getDouble("start"), it.getBoolean("seekable"), it.optString("quality"),
                )
            },
            o.optBoolean("testing"),
            devices,
            if (o.isNull("device")) null else devices.firstOrNull { it.id == o.getString("device") },
        )
    }

    /** A track's cover, as it is on the player's disk; null when it has none, or the player is too old to say. */
    fun cover(track: Long): ByteArray? {
        val c = URL("${player.base}/art/$track").openConnection() as HttpURLConnection
        return try {
            c.connectTimeout = 3000
            c.readTimeout = 20000
            if (c.responseCode == 200) c.inputStream.use { it.readBytes() } else null
        } finally {
            c.disconnect()
        }
    }

    fun playlists(): List<Playlist> =
        JSONArray(call("GET", "playlists")).map { Playlist(it.getLong("id"), it.getString("name")) }

    fun tracks(playlist: Long): List<Track> = JSONArray(call("GET", "playlists/$playlist/tracks")).map(::track)

    fun browse(path: String): Folder {
        val o = JSONObject(call("POST", "browse", JSONObject().put("path", path)))
        return Folder(
            o.getString("path"), if (o.isNull("parent")) null else o.getString("parent"),
            entries(o.getJSONArray("dirs")), entries(o.getJSONArray("files")),
        )
    }

    /** Tracks matching [query]; in one playlist, or in all of them when [playlist] is null. */
    fun search(query: String, playlist: Long?): Results {
        val body = JSONObject().put("query", query)
        if (playlist != null) body.put("playlist", playlist)
        val o = JSONObject(call("POST", "search", body))
        val hits = o.getJSONArray("hits").map { Hit(it.getLong("playlist"), it.getInt("index"), track(it.getJSONObject("track"))) }
        return Results(o.getInt("count"), hits)
    }

    fun formatTest(): FormatTest {
        val o = JSONObject(call("GET", "test"))
        return FormatTest(
            o.getString("stage"), o.getBoolean("running"), o.getString("device"), o.getInt("surveyed"), o.getInt("n"), o.getInt("total"),
            o.getString("label"), o.getString("sending"), o.getString("file"), o.getLong("question"), o.getString("summary"),
            o.optString("note"),
            o.getJSONArray("results").map { TestResult(it.getString("label"), it.getString("result")) },
        )
    }

    /** Test [device], or without one the device that barfoo's settings name. */
    fun startTest(device: Device?, quick: Boolean, fresh: Boolean) =
        post("test/start", "quick" to quick, "fresh" to fresh, "device" to (device?.id ?: ""))
    /** "plays", "silent", "wrong", "again", "ahead" or "skip", for question number [question]. */
    fun answerTest(question: Long, answer: String) = post("test/answer", "question" to question, "answer" to answer)
    fun stopTest() = post("test/stop")

    fun play(playlist: Long, index: Int) = post("play", "playlist" to playlist, "index" to index)
    fun pause() = post("pause")
    fun stop() = post("stop")
    fun next() = post("next")
    fun prev() = post("prev")
    fun seek(position: Double) = post("seek", "position" to position)
    fun output(name: String) = post("output", "output" to name)
    /** Play on a DLNA device. */
    fun dlnaOutput(device: Device) = post("output", "output" to "dlna", "device" to device.id)
    /** Play on this phone, app [client], at "low" or "high" quality. */
    fun phoneOutput(client: String, quality: String) =
        post("output", "output" to "phone", "client" to client, "quality" to quality)
    /** Tell barfoo how stream [gen] is going on this phone. */
    fun report(client: String, gen: Long, position: Double, state: String) =
        post("phone/report", "client" to client, "gen" to gen, "position" to position, "state" to state)

    /** The address of a stream from the player. */
    fun streamUrl(s: Stream): String = "http://${if (player.host.contains(':')) "[${player.host}]" else player.host}:${s.port}${s.path}"
    fun gain(mode: String) = post("gain", "gain" to mode)
    fun shuffle(on: Boolean) = post("shuffle", "on" to on)
    fun volume(level: Int) = post("volume", "level" to level)
    fun mute(on: Boolean) = post("volume", "muted" to on)
    fun create(name: String) = post("playlists", "name" to name)
    fun rename(playlist: Long, name: String) = post("playlists/$playlist/rename", "name" to name)
    fun delete(playlist: Long) = post("playlists/$playlist/delete")
    fun clear(playlist: Long) = post("playlists/$playlist/clear")
    fun add(playlist: Long, paths: List<String>) = post("playlists/$playlist/add", "paths" to JSONArray(paths))
    fun remove(playlist: Long, ids: List<Long>) = post("playlists/$playlist/remove", "ids" to JSONArray(ids))

    /** Search the network for DLNA renderers (a few seconds); they join the outputs. */
    fun dlnaSearch(): DlnaFound {
        val o = JSONObject(call("POST", "dlna/search"))
        val names = o.getJSONArray("found")
        return DlnaFound((0 until names.length()).map { names.getString(it) }, o.getInt("new"))
    }

    fun dlnaForget(device: Device) = post("dlna/forget", "id" to device.id)

    private fun isoPrefs(o: JSONObject): IsoPrefs {
        fun list(k: String) = o.getJSONArray(k).let { a -> (0 until a.length()).map { a.getString(it) } }
        val (multi, stereo) = list("multi") to list("stereo")
        // An older barfoo has no combined order.
        val order = if (o.has("order")) list("order") else multi + stereo
        return IsoPrefs(o.getBoolean("all"), o.getBoolean("both"), multi, stereo, order)
    }

    fun iso(): IsoPrefs = isoPrefs(JSONObject(call("GET", "iso")))

    fun setIso(p: IsoPrefs): IsoPrefs = isoPrefs(
        JSONObject(
            call(
                "POST", "iso",
                JSONObject().put("all", p.all).put("both", p.both).apply {
                    // The one list when both kinds are loaded; the two lists otherwise.
                    if (p.both) put("order", JSONArray(p.order)) else put("multi", JSONArray(p.multi)).put("stereo", JSONArray(p.stereo))
                },
            ),
        ),
    )
}
