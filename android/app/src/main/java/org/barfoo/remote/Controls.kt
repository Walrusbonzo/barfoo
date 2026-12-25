package org.barfoo.remote

import android.view.KeyEvent
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsFocusedAsState
import androidx.compose.foundation.layout.RowScope
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonColors
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.LocalRippleConfiguration
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusDirection
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.unit.dp

// Material's buttons. On a television the one that the remote is on is blue with white text, like the marked row of a list,
// as Material's own sign for it is too faint across a room; the others' text is lighter, to be read from there.

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun Marked(button: @Composable (MutableInteractionSource, Boolean) -> Unit) {
    val source = remember { MutableInteractionSource() }
    val focused by source.collectIsFocusedAsState()
    if (LocalTv.current) CompositionLocalProvider(LocalRippleConfiguration provides null) { button(source, focused) }
    else button(source, false)
}

@Composable
private fun marked(usual: ButtonColors, on: Boolean): ButtonColors = when {
    !LocalTv.current -> usual
    on -> usual.copy(containerColor = MaterialTheme.colorScheme.primary, contentColor = MaterialTheme.colorScheme.onPrimary)
    else -> usual.copy(contentColor = PlayingColor)
}

/** The filled one, for what a screen is for: always blue, so it gets a white edge too. */
@Composable
fun MainButton(onClick: () -> Unit, modifier: Modifier = Modifier, enabled: Boolean = true, content: @Composable RowScope.() -> Unit) =
    Marked { source, on ->
        Button(onClick, modifier, enabled, border = if (on) BorderStroke(3.dp, Color.White) else null, interactionSource = source, content = content)
    }

/** The one with a line around it. */
@Composable
fun LineButton(onClick: () -> Unit, modifier: Modifier = Modifier, enabled: Boolean = true, content: @Composable RowScope.() -> Unit) =
    Marked { source, on -> OutlinedButton(onClick, modifier, enabled, colors = marked(ButtonDefaults.outlinedButtonColors(), on), interactionSource = source, content = content) }

/** Text alone. */
@Composable
fun PlainButton(onClick: () -> Unit, modifier: Modifier = Modifier, enabled: Boolean = true, content: @Composable RowScope.() -> Unit) =
    Marked { source, on -> TextButton(onClick, modifier, enabled, colors = marked(ButtonDefaults.textButtonColors(), on), interactionSource = source, content = content) }

/**
 * For a text field: up and down leave it on a television, and OK brings the keyboard back. Compose sees to that by itself only
 * for remotes that Android calls a direction pad.
 */
@Composable
fun Modifier.remoteField(): Modifier {
    if (!LocalTv.current) return this
    val focus = LocalFocusManager.current
    val keyboard = LocalSoftwareKeyboardController.current
    return onPreviewKeyEvent { e ->
        val k = e.nativeKeyEvent
        val press = k.action == KeyEvent.ACTION_DOWN
        when (k.keyCode) {
            KeyEvent.KEYCODE_DPAD_DOWN -> { if (press) focus.moveFocus(FocusDirection.Down); true }
            KeyEvent.KEYCODE_DPAD_UP -> { if (press) focus.moveFocus(FocusDirection.Up); true }
            // To a button beside it; else the arrow is the text's.
            KeyEvent.KEYCODE_DPAD_RIGHT -> press && focus.moveFocus(FocusDirection.Right)
            KeyEvent.KEYCODE_DPAD_CENTER -> { if (!press) keyboard?.show(); true }
            else -> false
        }
    }
}
