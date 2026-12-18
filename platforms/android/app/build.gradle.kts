import java.nio.file.Files
import java.nio.file.StandardCopyOption
import org.gradle.api.DefaultTask
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.ValueSource
import org.gradle.api.provider.ValueSourceParameters
import org.gradle.api.tasks.Exec
import org.gradle.api.tasks.InputFile
import org.gradle.api.tasks.OutputDirectory
import org.gradle.api.tasks.PathSensitive
import org.gradle.api.tasks.PathSensitivity
import org.gradle.api.tasks.TaskAction

abstract class CopyRustJniLibraries : DefaultTask() {
    @get:InputFile
    @get:PathSensitive(PathSensitivity.NONE)
    abstract val arm64Library: RegularFileProperty

    @get:InputFile
    @get:PathSensitive(PathSensitivity.NONE)
    abstract val x64Library: RegularFileProperty

    @get:OutputDirectory
    abstract val outputDirectory: DirectoryProperty

    @TaskAction
    fun copyLibraries() {
        val output = outputDirectory.get().asFile
        output.deleteRecursively()

        copyLibrary(
            arm64Library.get().asFile,
            output.resolve("arm64-v8a/libmain.so")
        )
        copyLibrary(
            x64Library.get().asFile,
            output.resolve("x86_64/libmain.so")
        )
    }

    private fun copyLibrary(source: java.io.File, destination: java.io.File) {
        require(source.isFile) {
            "Rust Android library is missing: $source"
        }
        destination.parentFile.mkdirs()
        Files.copy(
            source.toPath(),
            destination.toPath(),
            StandardCopyOption.REPLACE_EXISTING
        )
    }
}


abstract class RustlsVerifierVersion :
    ValueSource<String, RustlsVerifierVersion.Parameters> {

    interface Parameters : ValueSourceParameters {
        val lockFile: RegularFileProperty
    }

    override fun obtain(): String {
        val crateName = "rustls-platform-verifier-android"
        val lines = parameters.lockFile.get().asFile.readLines()
        val nameIndex = lines.indexOfFirst {
            it.trim() == "name = \"$crateName\""
        }

        if (nameIndex < 0) {
            error("$crateName not found in Cargo.lock")
        }

        return lines.drop(nameIndex + 1)
            .firstOrNull { it.trimStart().startsWith("version = ") }
            ?.substringAfter('"', "")
            ?.substringBefore('"', "")
            ?.takeIf { it.isNotBlank() }
            ?: error("Could not read $crateName version from Cargo.lock")
    }
}

plugins {
    id("com.android.application")
}

val workspaceRoot = rootProject.projectDir.resolve("../..").canonicalFile
val sdkRoot = providers.environmentVariable("ANDROID_HOME")
    .orElse("${System.getProperty("user.home")}/Android/Sdk")
val ndkRoot = sdkRoot.map { "$it/ndk/30.0.16248370" }

val hostTag = when {
    System.getProperty("os.name").lowercase().contains("linux") ->
        "linux-x86_64"
    System.getProperty("os.name").lowercase().contains("mac") &&
        System.getProperty("os.arch") == "aarch64" ->
        "darwin-arm64"
    System.getProperty("os.name").lowercase().contains("mac") ->
        "darwin-x86_64"
    System.getProperty("os.name").lowercase().contains("windows") ->
        "windows-x86_64"
    else -> error("Unsupported NDK host: ${System.getProperty("os.name")}")
}

val ndkBin = ndkRoot.map {
    "$it/toolchains/llvm/prebuilt/$hostTag/bin"
}

val rustlsVerifierVersion = providers.of(RustlsVerifierVersion::class.java) {
    parameters.lockFile.set(
        rootProject.layout.projectDirectory.file("../../Cargo.lock")
    )
}

configurations.configureEach {
    resolutionStrategy.eachDependency {
        if (requested.group == "org.rustls" &&
            requested.name == "rustls-platform-verifier") {
            useVersion(rustlsVerifierVersion.get())
            because("The Android verifier version must match Cargo.lock")
        }
    }
}

fun registerRustBuild(name: String, target: String) =
    tasks.register<Exec>(name) {
        workingDir(workspaceRoot)
        commandLine(
            "cargo", "build", "--release",
            "-p", "katz-gui-android",
            "--target", target
        )
        environment("ANDROID_HOME", sdkRoot.get())
        environment("ANDROID_SDK_ROOT", sdkRoot.get())
        environment("ANDROID_NDK_HOME", ndkRoot.get())
        environment("ANDROID_NDK_ROOT", ndkRoot.get())
        environment(
            "PATH",
            "${ndkBin.get()}:${System.getenv("PATH") ?: ""}"
        )

        val targetKey = target.replace('-', '_')
        environment("CC_$targetKey", "${ndkBin.get()}/${target}26-clang")
        environment("CXX_$targetKey", "${ndkBin.get()}/${target}26-clang++")
        environment("AR_$targetKey", "${ndkBin.get()}/llvm-ar")
    }

val buildRustArm64 = registerRustBuild(
    "buildRustArm64",
    "aarch64-linux-android"
)

val buildRustX64 = registerRustBuild(
    "buildRustX64",
    "x86_64-linux-android"
)

val copyRustJniLibraries = tasks.register<CopyRustJniLibraries>(
    "copyRustJniLibraries"
) {
    dependsOn(buildRustArm64, buildRustX64)

    arm64Library.set(
        workspaceRoot.resolve(
            "target/aarch64-linux-android/release/libmain.so"
        )
    )
    x64Library.set(
        workspaceRoot.resolve(
            "target/x86_64-linux-android/release/libmain.so"
        )
    )
    outputDirectory.set(
        layout.buildDirectory.dir("generated/rustJniLibs")
    )
}

androidComponents {
    onVariants { variant ->
        variant.sources.jniLibs?.addGeneratedSourceDirectory(
            copyRustJniLibraries,
            CopyRustJniLibraries::outputDirectory
        )
    }
}

dependencies {
    implementation("org.rustls:rustls-platform-verifier")
    // The Rustls Android artifact does not declare this transitive dependency.
    implementation("org.jetbrains.kotlin:kotlin-stdlib:2.2.10")
}

val releaseKeystorePath =
    providers.environmentVariable("KATZ_ANDROID_KEYSTORE_PATH").orNull
val releaseKeystorePassword =
    providers.environmentVariable("KATZ_ANDROID_KEYSTORE_PASSWORD").orNull
val releaseKeyPassword =
    providers.environmentVariable("KATZ_ANDROID_KEY_PASSWORD").orNull

android {
    namespace = "com.katcodes420.katzbrowser"
    compileSdk = 37

    defaultConfig {
        applicationId = "com.katcodes420.katzbrowser"
        minSdk = 26
        targetSdk = 37
        versionCode = 1
        versionName = "0.1.0"
    }

    signingConfigs {
        create("release") {
            if (!releaseKeystorePath.isNullOrBlank() &&
                !releaseKeystorePassword.isNullOrBlank() &&
                !releaseKeyPassword.isNullOrBlank()) {
                storeFile = file(releaseKeystorePath)
                storeType = "JKS"
                storePassword = releaseKeystorePassword
                keyAlias = "katz-browser-release"
                keyPassword = releaseKeyPassword
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = signingConfigs.getByName("release")
        }
    }
}

