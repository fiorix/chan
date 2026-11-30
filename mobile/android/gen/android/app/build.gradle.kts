import java.util.Properties
import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("rust")
}

val tauriProperties = Properties().apply {
    val propFile = file("tauri.properties")
    if (propFile.exists()) propFile.inputStream().use { load(it) }
}

val signingNames = listOf(
    "CHAN_ANDROID_KEYSTORE", "CHAN_ANDROID_KEYSTORE_PASSWORD",
    "CHAN_ANDROID_KEY_ALIAS", "CHAN_ANDROID_KEY_PASSWORD",
)
val signingValues = signingNames.associateWith { providers.environmentVariable(it).orNull }
val signingConfigured = signingValues.values.any { it != null }
if (signingConfigured) {
    check(signingValues.values.all { !it.isNullOrBlank() }) {
        "Android signing requires all of: ${signingNames.joinToString()}"
    }
}

android {
    namespace = "app.chan.android"
    compileSdk = 36
    ndkVersion = "27.2.12479018"
    defaultConfig {
        applicationId = "app.chan.android"
        minSdk = 28
        targetSdk = 35
        versionCode = tauriProperties.getProperty("tauri.android.versionCode", "136000").toInt()
        versionName = tauriProperties.getProperty("tauri.android.versionName", "0.136.0")
    }
    if (signingConfigured) {
        signingConfigs.create("release") {
            storeFile = file(signingValues.getValue("CHAN_ANDROID_KEYSTORE")!!)
            storePassword = signingValues.getValue("CHAN_ANDROID_KEYSTORE_PASSWORD")
            keyAlias = signingValues.getValue("CHAN_ANDROID_KEY_ALIAS")
            keyPassword = signingValues.getValue("CHAN_ANDROID_KEY_PASSWORD")
        }
    }
    buildTypes {
        getByName("debug") {
            isDebuggable = true
            isJniDebuggable = true
            isMinifyEnabled = false
            packaging.jniLibs.keepDebugSymbols.add("**/*.so")
        }
        getByName("release") {
            optimization { enable = true }
            proguardFiles(*fileTree(".") {
                include("**/*.pro")
                exclude("build/**")
            }.files.toTypedArray())
            if (signingConfigured) signingConfig = signingConfigs.getByName("release")
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_1_8
        targetCompatibility = JavaVersion.VERSION_1_8
    }
    buildFeatures { buildConfig = true }
}

kotlin { compilerOptions { jvmTarget = JvmTarget.JVM_1_8 } }

rust { rootDirRel = "../../.." }

dependencies {
    implementation("androidx.webkit:webkit:1.12.1")
    implementation("androidx.browser:browser:1.8.0")
    implementation("androidx.appcompat:appcompat:1.7.1")
    implementation("androidx.activity:activity-ktx:1.10.1")
    implementation("com.google.android.material:material:1.12.0")
    implementation("androidx.lifecycle:lifecycle-process:2.10.0")
    testImplementation("junit:junit:4.13.2")
}

apply(from = file("tauri.build.gradle.kts"))
