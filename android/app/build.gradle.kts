plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

android {
    namespace = "org.barfoo.remote"
    compileSdk = 36

    defaultConfig {
        applicationId = "org.barfoo.remote"
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
        // barfoo's engine is built for these only (android/native/build-engine.sh); a library's
        // own builds for others would otherwise offer the app to devices it can't run on.
        ndk {
            abiFilters += listOf("arm64-v8a", "armeabi-v7a", "x86_64")
        }
    }
    buildFeatures {
        compose = true
    }
    // Player mode runs barfoo (jniLibs/<abi>/libbarfoo.so, from android/native/build-engine.sh)
    // as a program, so the libraries must be unpacked onto the device, not read from the APK.
    packaging {
        jniLibs {
            useLegacyPackaging = true
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

dependencies {
    implementation(platform("androidx.compose:compose-bom:2025.09.00"))
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.activity:activity-compose:1.11.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
}
