package org.barfoo.remote

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay
import androidx.compose.ui.text.style.TextOverflow
import kotlinx.coroutines.launch

/**
 * The format test, answered from the room the music is in. barfoo runs it, on the renderer
 * chosen here (at first the one in use), and waits at each question; its own window shows the
 * same test. Opened for one renderer ([fixed]: Player mode's Settings), it tests that one and
 * offers no other.
 */
@Composable
fun FormatTestScreen(remote: Remote, fixed: Device? = null, close: () -> Unit) {
    var test by remember { mutableStateOf<FormatTest?>(null) }
    var error by remember { mutableStateOf<String?>(null) }
    var quick by remember { mutableStateOf(true) }
    var fresh by remember { mutableStateOf(false) }
    // The last question answered here: its buttons are off until the next one.
    var answered by remember { mutableStateOf(-1L) }
    val devices = remote.status?.devices ?: listOf()
    var chosen by remember { mutableStateOf(fixed) }
    // Until one is chosen here, the one in use.
    val device = chosen ?: remote.status?.device
    val scope = rememberCoroutineScope()
    BackHandler(onBack = close)

    LaunchedEffect(Unit) {
        while (true) {
            if (remote.visible) {
                try {
                    test = remote.call { it.formatTest() }
                    error = null
                } catch (e: Exception) {
                    error = e.message ?: "No answer"
                }
            }
            delay(700)
        }
    }
    fun send(failed: () -> Unit = {}, block: (Api) -> Unit) {
        scope.launch {
            try {
                remote.call(block)
                test = remote.call { it.formatTest() }
                error = null
            } catch (e: Exception) {
                failed()
                error = e.message ?: "Request failed"
            }
        }
    }

    val t = test
    val running = t?.running == true
    // The phone is in use all through the test, with long waits between touches.
    val view = LocalView.current
    DisposableEffect(running) {
        view.keepScreenOn = running
        onDispose { view.keepScreenOn = false }
    }

    Column(Modifier.fillMaxSize()) {
        Row(Modifier.padding(4.dp), verticalAlignment = Alignment.CenterVertically) {
            TextButton(onClick = close) { Text("←", style = MaterialTheme.typography.titleLarge) }
            Text(
                if (fixed != null) "Test formats on ${fixed.name}" else "Test formats",
                style = MaterialTheme.typography.titleMedium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            if (running) {
                TextButton(enabled = t?.stage != "stopping", onClick = { send { it.stopTest() } }) { Text("Stop test") }
            }
        }
        HorizontalDivider()
        error?.let { Text(it, Modifier.padding(16.dp), color = MaterialTheme.colorScheme.error) }
        if (t == null) return@Column

        Column(Modifier.fillMaxWidth().padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            if (!running) {
                if (t.summary.isNotEmpty()) Text(t.summary, style = MaterialTheme.typography.titleMedium)
                Text(
                    "Plays part of a track in each of your music's formats on ${device?.name ?: "the DLNA amp"}, and asks what you hear. " +
                        "What is found is kept as you go, so you can stop and carry on another time.",
                )
                Text("It plays at the current volume: check it before you start.", color = MaterialTheme.colorScheme.error)
                if (fixed == null && devices.size > 1) {
                    devices.forEach { d ->
                        Row(
                            Modifier.fillMaxWidth().selectable(selected = d == device, role = Role.RadioButton) { chosen = d },
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            RadioButton(selected = d == device, onClick = null, modifier = Modifier.padding(end = 12.dp))
                            Text(d.name, style = MaterialTheme.typography.titleMedium)
                        }
                    }
                }
                Option("Quick", "Test only the best version of each format, and take it that lesser ones play too.", quick) { quick = it }
                Option("Start over", "Test again what was tested before.", fresh) { fresh = it }
                Button(modifier = Modifier.fillMaxWidth(), onClick = { send { it.startTest(device, quick, fresh) } }) { Text("Start") }
            } else {
                val of = if (t.n > 0 && t.total > 0) "  ·  ${t.n} of ${t.total}" else ""
                if (t.stage == "finding" || t.stage == "survey" || t.total == 0) {
                    LinearProgressIndicator(Modifier.fillMaxWidth())
                } else {
                    LinearProgressIndicator(progress = { (t.n - 1).coerceAtLeast(0) / t.total.toFloat() }, modifier = Modifier.fillMaxWidth())
                }
                when (t.stage) {
                    "finding" -> Text("Looking for ${t.device.ifEmpty { "the amp" }}…")
                    "survey" -> Text(if (t.surveyed == 0) "Looking through your music…" else "Looking through your music: ${t.surveyed} tracks")
                    "stopping" -> Text("Stopping…")
                    else -> {
                        Text(t.label, style = MaterialTheme.typography.titleLarge)
                        Text("Sending ${t.sending}$of", style = MaterialTheme.typography.bodyMedium)
                        Text(t.file, style = MaterialTheme.typography.bodySmall, maxLines = 2)
                        if (t.note.isNotEmpty()) Text(t.note, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.primary)
                        val asking = t.stage == "asking" && t.question != answered
                        Text(if (asking) "What do you hear?" else "Waiting for ${t.device.ifEmpty { "the amp" }} to play…", style = MaterialTheme.typography.titleMedium)
                        fun answer(a: String) {
                            val q = t.question
                            answered = q
                            send({ answered = -1 }) { it.answerTest(q, a) }
                        }
                        Button(
                            modifier = Modifier.fillMaxWidth().heightIn(min = 64.dp),
                            enabled = asking,
                            onClick = { answer("plays") },
                        ) { Text("Sounds right", style = MaterialTheme.typography.titleMedium) }
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            OutlinedButton(modifier = Modifier.weight(1f).heightIn(min = 56.dp), enabled = asking, onClick = { answer("silent") }) { Text("Silent") }
                            OutlinedButton(modifier = Modifier.weight(1f).heightIn(min = 56.dp), enabled = asking, onClick = { answer("wrong") }) { Text("Noise or wrong speakers") }
                        }
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            TextButton(modifier = Modifier.weight(1f), enabled = asking, onClick = { answer("again") }) { Text("Play again") }
                            TextButton(modifier = Modifier.weight(1f), enabled = asking, onClick = { answer("ahead") }) { Text("Skip ahead") }
                            TextButton(modifier = Modifier.weight(1f), enabled = asking, onClick = { answer("skip") }) { Text("Skip format") }
                        }
                    }
                }
            }
        }
        if (t.results.isNotEmpty()) HorizontalDivider()
        LazyColumn(Modifier.weight(1f)) {
            items(t.results.asReversed()) { r ->
                Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 6.dp)) {
                    Text(r.label, Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium)
                    Spacer(Modifier.size(12.dp))
                    Text(
                        when (r.result) {
                            "plays" -> "plays"
                            "silent" -> "silent"
                            "wrong" -> "wrong"
                            else -> "not supported"
                        },
                        style = MaterialTheme.typography.bodyMedium,
                        color = if (r.result == "plays") MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.error,
                    )
                }
            }
        }
    }
}

@Composable
private fun Option(name: String, detail: String, on: Boolean, change: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth().toggleable(value = on, role = Role.Checkbox, onValueChange = change),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Checkbox(checked = on, onCheckedChange = null, modifier = Modifier.padding(end = 12.dp))
        Column {
            Text(name, style = MaterialTheme.typography.titleMedium)
            Text(detail, style = MaterialTheme.typography.bodySmall)
        }
    }
}
