package org.barfoo.remote

import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.DocumentsContract
import android.provider.Settings
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LifecycleEventEffect

/**
 * Player mode's music sources: the library folders barfoo may add from, on SMB or NFS shares
 * or on this device. Saving has the engine read them again.
 */
@Composable
fun SourcesScreen(close: () -> Unit) {
    val context = LocalContext.current
    var sources by remember { mutableStateOf(Engine.sources(context)) }
    var addingShare by remember { mutableStateOf(false) }
    var addingNfs by remember { mutableStateOf(false) }
    var removing by remember { mutableStateOf<String?>(null) }
    var picking by remember { mutableStateOf(false) }
    var problem by remember { mutableStateOf<String?>(null) }
    val tv = LocalTv.current
    fun save(s: Sources) {
        sources = s
        Engine.saveSources(context, s)
    }

    // A folder on this device, from the system's folder picker. barfoo reads it by its path,
    // which needs "All files access": the picker alone gives access to media files only, and
    // disc images and cue sheets aren't media to Android.
    val pick = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        val path = uri?.let { localPath(it) } ?: return@rememberLauncherForActivityResult
        if (path !in sources.folders) save(sources.copy(folders = sources.folders + path))
    }
    fun hasFilesAccess() = Build.VERSION.SDK_INT < 30 || Environment.isExternalStorageManager()
    var filesAccess by remember { mutableStateOf(hasFilesAccess()) }
    // It is given on a screen of the system's.
    LifecycleEventEffect(Lifecycle.Event.ON_RESUME) { filesAccess = hasFilesAccess() }
    val askStorage = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {}

    if (picking) {
        FolderPicker { path ->
            picking = false
            if (path != null && path !in sources.folders) save(sources.copy(folders = sources.folders + path))
        }
        return
    }
    BackHandler(onBack = close)
    Column(Modifier.fillMaxSize().padding(16.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text("Music sources", style = MaterialTheme.typography.headlineSmall, modifier = Modifier.weight(1f))
            PlainButton(onClick = close) { Text("Done") }
        }
        Text(
            "Folders that Add music… can add from: on SMB or NFS shares, or on this device.",
            style = MaterialTheme.typography.bodySmall,
        )
        Spacer(Modifier.size(12.dp))
        LazyColumn(Modifier.weight(1f)) {
            if (sources.folders.isEmpty()) {
                item { Text("None yet.", Modifier.padding(vertical = 12.dp)) }
            }
            items(sources.folders, key = { it }) { f ->
                Row(Modifier.fillMaxWidth().padding(vertical = 6.dp), verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text(f.trimEnd('/').substringAfterLast('/'), style = MaterialTheme.typography.titleMedium)
                        Text(f, style = MaterialTheme.typography.bodySmall, maxLines = 2, overflow = TextOverflow.Ellipsis)
                    }
                    PlainButton(onClick = { removing = f }) { Text("Remove") }
                }
                HorizontalDivider()
            }
        }
        if (!filesAccess && sources.folders.any { !it.startsWith("smb://", ignoreCase = true) && !it.startsWith("nfs://", ignoreCase = true) }) {
            Text(
                "barfoo needs All files access to read the folders on this device.",
                color = MaterialTheme.colorScheme.error,
                style = MaterialTheme.typography.bodySmall,
            )
        }
        problem?.let { Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            MainButton(onClick = { addingShare = true }, modifier = Modifier.weight(1f).begin()) { Text("Add SMB share") }
            MainButton(onClick = { addingNfs = true }, modifier = Modifier.weight(1f)) { Text("Add NFS share") }
            LineButton(
                onClick = {
                    if (!hasFilesAccess()) {
                        // Where the screen for this app is missing, the one for all; a television may have neither.
                        val screens = listOf(
                            Intent(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION, Uri.parse("package:${context.packageName}")),
                            Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION),
                        )
                        if (screens.none { runCatching { context.startActivity(it) }.isSuccess }) {
                            problem = "This device has no screen for giving All files access. From a computer: adb shell appops set ${context.packageName} MANAGE_EXTERNAL_STORAGE allow"
                        }
                    } else if (Build.VERSION.SDK_INT < 30) {
                        askStorage.launch(android.Manifest.permission.READ_EXTERNAL_STORAGE)
                    }
                    // Televisions often have no picker: barfoo's own there.
                    if (tv) picking = true else if (runCatching { pick.launch(null) }.isFailure) picking = true
                },
                modifier = Modifier.weight(1f),
            ) { Text("Add device folder") }
        }
    }

    if (addingShare) {
        ShareDialog { added ->
            addingShare = false
            if (added != null) {
                val (folder, login) = added
                val logins = sources.logins.filter { !it.share.equals(login?.share, ignoreCase = true) } + listOfNotNull(login)
                save(sources.copy(folders = if (folder in sources.folders) sources.folders else sources.folders + folder, logins = logins))
            }
        }
    }
    if (addingNfs) {
        NfsDialog { added ->
            addingNfs = false
            if (added != null) {
                val (folder, export) = added
                val exports = if (sources.exports.any { it.equals(export, ignoreCase = true) }) sources.exports else sources.exports + export
                save(sources.copy(folders = if (folder in sources.folders) sources.folders else sources.folders + folder, exports = exports))
            }
        }
    }
    removing?.let { f ->
        AlertDialog(
            onDismissRequest = { removing = null },
            title = { Text("Remove this source?") },
            text = { Text("$f\n\nTracks already in playlists stay there.") },
            confirmButton = {
                PlainButton(onClick = {
                    removing = null
                    val folders = sources.folders - f
                    // A share's login goes once no folder on that share is left.
                    val logins = sources.logins.filter { l -> folders.any { shareOf(it).equals(l.share, ignoreCase = true) } }
                    // An export goes once no folder in it is left.
                    val exports = sources.exports.filter { e -> folders.any { inExport(it, e) } }
                    save(Sources(folders, logins, exports))
                }) { Text("Remove") }
            },
            dismissButton = { PlainButton(onClick = { removing = null }) { Text("Cancel") } },
        )
    }
}

private typealias Sources = Engine.Sources

/** Whether `nfs://server/export/a` is in the export `//server/export`. */
private fun inExport(folder: String, export: String): Boolean {
    if (!folder.startsWith("nfs://", ignoreCase = true)) return false
    val root = "nfs:" + export.trimEnd('/')
    return folder.equals(root, ignoreCase = true) || folder.startsWith("$root/", ignoreCase = true)
}

/** `smb://server/share/a/b` → `//server/share`, as logins are kept. */
private fun shareOf(folder: String): String {
    if (!folder.startsWith("smb://", ignoreCase = true)) return ""
    val parts = folder.substring(6).split('/')
    return if (parts.size >= 2) "//${parts[0]}/${parts[1]}" else ""
}

/**
 * The path of a folder chosen in the system's picker. Only folders on shared storage have
 * one (`primary:Music` → /storage/emulated/0/Music; an SD card `1234-5678:Music` →
 * /storage/1234-5678/Music).
 */
private fun localPath(tree: Uri): String? {
    val id = runCatching { DocumentsContract.getTreeDocumentId(tree) }.getOrNull() ?: return null
    val volume = id.substringBefore(':')
    val rest = id.substringAfter(':', "")
    val base = if (volume == "primary") Environment.getExternalStorageDirectory().path else "/storage/$volume"
    return if (rest.isEmpty()) base else "$base/$rest"
}

/** The keyboard's button goes on to the next field. */
private val next = KeyboardOptions(imeAction = ImeAction.Next)

/** Servers that make themselves known on the network, to be chosen instead of typed. Not all do. */
@Composable
private fun Servers(service: String, choose: (String) -> Unit) {
    val context = LocalContext.current
    val found = remember { Discovery(context.applicationContext, service) }
    DisposableEffect(Unit) {
        found.start()
        onDispose { found.stop() }
    }
    if (found.players.isEmpty()) return
    Text("Found on the network:", style = MaterialTheme.typography.bodySmall)
    found.players.forEach { p ->
        PlainButton(onClick = { choose(p.host) }) { Text("${p.name} (${p.host})", maxLines = 1, overflow = TextOverflow.Ellipsis) }
    }
}

/** Asks for a share: its server, share name, folder and login. Gives back (folder, login). */
@Composable
private fun ShareDialog(done: (Pair<String, Engine.Login?>?) -> Unit) {
    var server by remember { mutableStateOf("") }
    var share by remember { mutableStateOf("") }
    var folder by remember { mutableStateOf("") }
    var user by remember { mutableStateOf("") }
    var password by remember { mutableStateOf("") }
    fun bare(s: String) = s.trim().trim('/', '\\').replace('\\', '/')
    val ok = bare(server).isNotEmpty() && bare(share).isNotEmpty() && !bare(share).contains('/') && ".." !in bare(folder).split('/')
    AlertDialog(
        onDismissRequest = { done(null) },
        title = { Text("Add an SMB share") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Servers("_smb._tcp") { server = it }
                OutlinedTextField(server, { server = it }, Modifier.begin().remoteField(), label = { Text("Server (name or address)") }, singleLine = true, keyboardOptions = next)
                OutlinedTextField(share, { share = it }, Modifier.remoteField(), label = { Text("Share") }, singleLine = true, keyboardOptions = next)
                OutlinedTextField(folder, { folder = it }, Modifier.remoteField(), label = { Text("Folder in the share (optional)") }, singleLine = true, keyboardOptions = next)
                OutlinedTextField(user, { user = it }, Modifier.remoteField(), label = { Text("User (empty: guest)") }, singleLine = true, keyboardOptions = next)
                OutlinedTextField(
                    password, { password = it }, Modifier.remoteField(), label = { Text("Password") }, singleLine = true,
                    visualTransformation = PasswordVisualTransformation(),
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password, imeAction = ImeAction.Done),
                )
            }
        },
        confirmButton = {
            PlainButton(enabled = ok, onClick = {
                val root = "//${bare(server)}/${bare(share)}"
                val path = "smb:$root" + bare(folder).let { if (it.isEmpty()) "" else "/$it" }
                val login = if (user.isBlank()) null else Engine.Login(root, user.trim(), password)
                done(path to login)
            }) { Text("Add") }
        },
        dismissButton = { PlainButton(onClick = { done(null) }) { Text("Cancel") } },
    )
}

/**
 * Asks for an NFS export: its server, the export's path and a folder in it. Gives back
 * (folder, export) as `nfs://server/export/folder` and `//server/export`.
 */
@Composable
private fun NfsDialog(done: (Pair<String, String>?) -> Unit) {
    var server by remember { mutableStateOf("") }
    var export by remember { mutableStateOf("") }
    var folder by remember { mutableStateOf("") }
    fun bare(s: String) = s.trim().trim('/')
    val ok = bare(server).isNotEmpty() && !bare(server).contains('/') && bare(export).isNotEmpty() &&
        (".." !in bare(export).split('/')) && (".." !in bare(folder).split('/'))
    AlertDialog(
        onDismissRequest = { done(null) },
        title = { Text("Add an NFS share") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Servers("_nfs._tcp") { server = it }
                OutlinedTextField(server, { server = it }, Modifier.begin().remoteField(), label = { Text("Server (name or address)") }, singleLine = true, keyboardOptions = next)
                OutlinedTextField(export, { export = it }, Modifier.remoteField(), label = { Text("Export (e.g. /srv/music)") }, singleLine = true, keyboardOptions = next)
                OutlinedTextField(folder, { folder = it }, Modifier.remoteField(), label = { Text("Folder in the export (optional)") }, singleLine = true)
                Text(
                    "The server must let apps connect: on Linux, the export needs the insecure option.",
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        },
        confirmButton = {
            PlainButton(enabled = ok, onClick = {
                val root = "//${bare(server)}/${bare(export)}"
                done("nfs:$root" + bare(folder).let { if (it.isEmpty()) "" else "/$it" } to root)
            }) { Text("Add") }
        },
        dismissButton = { PlainButton(onClick = { done(null) }) { Text("Cancel") } },
    )
}
