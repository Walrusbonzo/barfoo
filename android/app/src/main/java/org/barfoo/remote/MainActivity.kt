package org.barfoo.remote

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.mutableStateOf

class MainActivity : ComponentActivity() {
    private lateinit var discovery: Discovery
    private val foreground = mutableStateOf(false)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        discovery = Discovery(applicationContext)
        setContent { App(discovery) { foreground.value } }
    }

    override fun onStart() {
        super.onStart()
        foreground.value = true
        discovery.start()
    }

    override fun onStop() {
        foreground.value = false
        discovery.stop()
        super.onStop()
    }
}
