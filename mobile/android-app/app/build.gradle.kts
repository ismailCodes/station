plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "dev.phonestation.v2"
    compileSdk = 35

    defaultConfig {
        applicationId = "dev.phonestation.v2"
        minSdk = 29
        targetSdk = 35
        versionCode = 25
        versionName = "3.1.0-gecko-browser"
        ndk {
            abiFilters += listOf("arm64-v8a")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    packaging {
        jniLibs {
            // Compresses libmozglue/libxul arm64-v8a inside APK (~178 MB -> ~75 MB for fast OTA!).
            useLegacyPackaging = true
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
    // Station v3 Standalone Android Browser: Mozilla GeckoView 140 ESR (arm64-v8a AAR, compileSdk 35)
    implementation("org.mozilla.geckoview:geckoview-arm64-v8a:140.0.20250707120347")
    testImplementation("junit:junit:4.13.2")
}
