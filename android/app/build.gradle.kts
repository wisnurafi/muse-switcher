import java.io.File
import java.util.Base64

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// Release signing, in order of preference:
//  1. A fixed keystore supplied through the environment (CI secrets):
//     ANDROID_KEYSTORE_BASE64 (the .jks, base64) or ANDROID_KEYSTORE_PATH,
//     plus ANDROID_KEYSTORE_PASSWORD, ANDROID_KEY_ALIAS, ANDROID_KEY_PASSWORD.
//     This is the recommended setup: the same key every release, so a new
//     APK installs cleanly over the old one.
//  2. No secrets: the release build falls back to debug signing so the APK
//     is always installable for sideloading with zero setup. Honest cost:
//     a CI runner generates a fresh debug key per machine, so Android may
//     refuse to update an install signed by a different runner's key and
//     the user would have to uninstall first (losing local accounts).
val keystoreBase64: String? = System.getenv("ANDROID_KEYSTORE_BASE64")?.takeIf { it.isNotBlank() }
val keystorePath: String? = System.getenv("ANDROID_KEYSTORE_PATH")?.takeIf { it.isNotBlank() }
val releaseKeystore: File? = when {
    keystoreBase64 != null -> {
        val f = layout.buildDirectory.file("release-keystore.jks").get().asFile
        f.parentFile.mkdirs()
        f.writeBytes(Base64.getDecoder().decode(keystoreBase64))
        f
    }
    keystorePath != null && File(keystorePath).exists() -> File(keystorePath)
    else -> null
}

android {
    namespace = "com.fallahibagaskara.museswitcher"
    compileSdk = 35

    defaultConfig {
        applicationId = "com.fallahibagaskara.museswitcher"
        minSdk = 26
        targetSdk = 35
        versionCode = 46
        versionName = "2.1.1"
    }

    signingConfigs {
        if (releaseKeystore != null) {
            create("release") {
                storeFile = releaseKeystore
                storePassword = System.getenv("ANDROID_KEYSTORE_PASSWORD") ?: ""
                keyAlias = System.getenv("ANDROID_KEY_ALIAS") ?: ""
                keyPassword = System.getenv("ANDROID_KEY_PASSWORD") ?: ""
            }
        }
    }

    buildTypes {
        release {
            // No minification: nothing to gain at this size, and R8 keep-rule
            // surprises are exactly the kind of first-CI failure to avoid.
            isMinifyEnabled = false
            signingConfig = if (releaseKeystore != null) {
                signingConfigs.getByName("release")
            } else {
                signingConfigs.getByName("debug")
            }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }
}

dependencies {
    // Deliberately tiny: platform Views + org.json, no Compose, no
    // AppCompat. androidx.webkit 1.12.0 carries the Multi-Profile API
    // (ProfileStore / WebViewCompat.setProfile, since 1.9) and
    // CookieManagerCompat.getCookieInfo; coroutines for the send/poll
    // engine. Nothing else.
    implementation("androidx.webkit:webkit:1.12.0")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.8.1")
    // JVM unit tests for the pure team/markdown/store logic. Test-only:
    // nothing here ships in the APK. org.json is the real implementation
    // (the android.jar stub throws on the JVM).
    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20240303")
}
