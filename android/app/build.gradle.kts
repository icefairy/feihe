import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

// ── Rust 引擎（feihe-core）的交叉编译 ─────────────────────────────────
//
// 引擎是 Rust 写的 `android/jni`（feihe-android），产物是一个 arm64-v8a 的 .so。
// 它**不**走 AGP 的 externalNativeBuild（那是 CMake 的地盘），而是直接调 cargo，
// 再把产物拷成 jniLibs 期望的目录形状。
//
// 三处环境依赖，缺任何一处都会在构建时明确报错（而不是悄悄出一个没有引擎的包）：
//   - cargo（Rust 工具链）
//   - aarch64-linux-android 目标（`rustup target add aarch64-linux-android`）
//   - NDK 里的 clang（当链接器用）
// ── 版本号 ─────────────────────────────────────────────────────────
//
// 以仓库根目录的 `Cargo.toml` 为**唯一真相**，和 `installer/build_setup.ps1` 一条规矩。
// 以前这里是写死的 `"0.1.0-skeleton"`：升到 0.3.x 之后没人记得改，结果桌面的安装包
// 叫 0.3.18、手机上装的还是 0.1.0——用户报版本号时会被直接带偏，而且「设置 → 应用」
// 里看到的和引擎自己报的 `0.3.18` 对不上，像是两个软件。
val appVersion: String = run {
    val cargo = rootProject.file("../Cargo.toml")
    val m = Regex("""(?m)^version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)""").find(cargo.readText())
        ?: throw GradleException("读不到 ${cargo.path} 里的 version，APK 版本号没法确定")
    m.groupValues[1]
}

/**
 * `versionCode`：semver 压成整数（major*10000 + minor*100 + patch）。
 *
 * 0.3.18 → 318。这样版本号升了 code 一定跟着升，不用人肉维护第二个数字；
 * 也留了 100 个 patch、10000 个 minor 的余量。
 */
val appVersionCode: Int = appVersion.split(".").let { (maj, min, pat) ->
    maj.toInt() * 10000 + min.toInt() * 100 + pat.toInt()
}

val localProps = Properties().apply {
    val f = rootProject.file("local.properties")
    if (f.exists()) f.inputStream().use { load(it) }
}

val sdkDir: String = localProps.getProperty("sdk.dir")
    ?: System.getenv("ANDROID_HOME")
    ?: System.getenv("ANDROID_SDK_ROOT")
    ?: ""

/** NDK 版本。和 SDK 里 `ndk/` 下的目录名一致，换 NDK 要同步改这里。 */
val ndkVersion = "26.3.11579264"

val rustTarget = "aarch64-linux-android"

/**
 * NDK 的 host 目录。Windows 是 `windows-x86_64`，Linux/macOS 各自不同，
 * 所以这里现场看一眼而不是写死。
 */
fun ndkHostBin(): File {
    val ndk = File(sdkDir, "ndk/$ndkVersion")
    val prebuilt = File(ndk, "toolchains/llvm/prebuilt")
    val host = prebuilt.listFiles()?.firstOrNull()
        ?: throw GradleException("找不到 NDK：$ndk。检查 local.properties 的 sdk.dir，或先装 NDK $ndkVersion")
    return File(host, "bin")
}

/**
 * 链接器用 `clang.exe` 而不是 `aarch64-linux-android24-clang.cmd`。
 *
 * 那个 `.cmd` 包装脚本在 Windows 上会把 `-Wl,--version-script=...` 这类参数搞坏
 * （cmd 的引号规则），报错还是 GBK 编码的中文「此时不应有 --version-script」。
 * 直接用 clang 并显式给 `--target`，行为和 NDK 的包装脚本一致，但不经过 cmd。
 */
fun ndkClang(): File {
    val bin = ndkHostBin()
    return bin.listFiles()?.firstOrNull { it.name == "clang.exe" || it.name == "clang" }
        ?: throw GradleException("NDK 里找不到 clang：$bin")
}

val rustJniLibs = layout.buildDirectory.dir("rustJniLibs")
val rustSo = rootProject.file("jni/target/$rustTarget/release/libfeihe_android.so")

val buildRust by tasks.registering(Exec::class) {
    group = "build"
    description = "交叉编译 feihe-core 到 $rustTarget（arm64-v8a）"
    workingDir = rootProject.file("jni")

    // 只在源码真的变了才重编。core 那边一改，这里就必须跟着重跑，
    // 否则会出现「改了 Rust，装上去行为没变」这种最难查的情况。
    inputs.dir(rootProject.file("jni/src"))
    inputs.file(rootProject.file("jni/Cargo.toml"))
    inputs.dir(rootProject.file("../core/src"))
    inputs.file(rootProject.file("../core/Cargo.toml"))
    // 词库数据也要算输入：base.bin 是 build.rs 从 ../src/ 编出来的，只盯 core/src
    // 会漏掉「换了词库、.so 还是旧的」——2026-11-06 扩词库时就真踩过一次。
    // 整个 src/ 目录都算（dict.txt / extra_*.txt / user_dict.txt，含被
    // FEIHE_NO_USER_DICT 排除的：排除与否本身就是构建输入）。
    inputs.dir(rootProject.file("../src"))
    outputs.file(rustSo)

    environment(
        "CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER",
        ndkClang().absolutePath,
    )
    // 仓库根目录的 rust-toolchain.toml 是给 Windows 桌面构建固定 llvm-mingw 的
    // （channel = "stable-x86_64-pc-windows-gnu"），cargo 在 android/jni 下会继承到它，
    // 这没问题：aarch64-linux-android 的 std 就装在**同一个** toolchain 上
    // （`rustup show` 的 installed targets 里有它），交叉编译不需要 Linux 宿主。
    //
    // 以前这里用 RUSTUP_TOOLCHAIN 强制切到 stable-x86_64-unknown-linux-gnu，本机那份
    // 是坏的（rustup run 报 missing manifest），于是 :app:buildRust 必失败，而同一台
    // 机器上手动 cargo build 完全正常。不覆盖、用默认配置，少一个必炸的环境假设。
    environment.remove("RUSTUP_TOOLCHAIN")
    // 清掉可能从宿主 shell 漏进来的交叉编译专用变量：它们会让 host 侧的
    // build script / proc-macro 按 android 目标链接而失败。
    environment.remove("CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER")
    environment("RUSTFLAGS", "-Clink-arg=--target=aarch64-linux-android24")
    // 和 Windows 侧的发布构建同一个开关：**绝不能**把本机的个人词库
    // （`src/user_dict.txt`，从搜狗导出的真实打字记录）编进要发出去的包里。
    // 不设它 base.bin 会从 46k 条涨到 98k 条，而且那些词是用户自己的。
    environment("FEIHE_NO_USER_DICT", "1")

    commandLine("cargo", "build", "--release", "--target", rustTarget)
}

val syncRustLib by tasks.registering(Copy::class) {
    group = "build"
    description = "把编译好的 .so 拷成 jniLibs 期望的目录结构"
    dependsOn(buildRust)
    from(rootProject.file("jni/target/$rustTarget/release")) { include("libfeihe_android.so") }
    into(rustJniLibs.map { it.dir("arm64-v8a") })
    // `jniLibs.srcDirs` 指向的是 rustJniLibs **根目录**，AAPT 会把下面每个子目录
    // 都当成一个 ABI 打进去——`abiFilters` 只筛选「声明了的 ABI 是否存在」，拦不住
    // 一个没声明但确实躺在那儿的目录。x86_64 目录是给模拟器验证用的，留着它就会
    // 让正式包凭空多 6MB。所以每次同步 arm64 时顺手把 x86_64 删掉。
    doLast { rustJniLibs.get().dir("x86_64").asFile.deleteRecursively() }
}

// 仅用于本地模拟器验证（x86_64 模拟器跑不了 arm64 的 .so）。
// **必须显式 `gradle syncRustLibX86` 才会跑**，不挂在 preBuild 上。
// 不参与发布：syncRustLib 会删掉这个目录，且 abiFilters 只有 arm64-v8a。
val syncRustLibX86 by tasks.registering(Copy::class) {
    dependsOn(syncRustLib)
    from(rootProject.file("jni/target/x86_64-linux-android/release")) { include("libfeihe_android.so") }
    into(rustJniLibs.map { it.dir("x86_64") })
}

// ── 编译用签名 ────────────────────────────────────────────────────
//
// 密钥库（keystore/feihe-release.p12）和密码（keystore/keystore.properties）
// 都跟着仓库走。这是**自签名**，唯一作用是：同一台机器、同一份 key 打出来的包
// 能覆盖安装、共享同一个数据目录。它不代表任何身份，也不是机密。
//
// 为什么 debug 也用它：Android 只在签名相同的时候才允许覆盖安装。debug 用默认的
// 调试 key，release 用这把 key，两者签名不同，从 debug 换到 release 就必须先卸载——
// 一卸载，用户词库和设置全没了。统一成一把 key 之后可以直接覆盖升级。
val signingProps = Properties().apply {
    val f = rootProject.file("keystore/keystore.properties")
    if (f.exists()) f.inputStream().use { load(it) }
}

/**
 * 密钥库真的在磁盘上才算数。这里不抛异常，因为 `assembleDebug` 在没 key 时
 * 也应该能用（AGP 会自动退回调试签名）；只有 release 缺 key 才算错误，
 * 那个检查放在文件末尾。
 */
val signingReady: Boolean = signingProps.getProperty("storeFile")
    ?.let { rootProject.file(it).isFile } == true

android {
    namespace = "com.feihe.ime"
    compileSdk = 34

    defaultConfig {
        applicationId = "com.feihe.ime"
        // 24 是「能跑 InputMethodService 的新 API」和「还值得支持的老机器」的折中。
        // Android 7.0 以下的份额已经不值得为它牺牲任何 API。
        minSdk = 24
        targetSdk = 34
        versionCode = appVersionCode
        versionName = appVersion

        // Rust 侧只编了 arm64。写成显式的：不写的话 AGP 会为每个 ABI 找 .so，
        // 缺了就报「找不到 libfeihe_android.so」，看起来像是打包出错。
        ndk { abiFilters += listOf("arm64-v8a") }
    }

    signingConfigs {
        if (signingReady) {
            create("feihe") {
                storeFile = rootProject.file(signingProps.getProperty("storeFile"))
                storePassword = signingProps.getProperty("storePassword")
                keyAlias = signingProps.getProperty("keyAlias")
                keyPassword = signingProps.getProperty("keyPassword")
                // v2 是 Android 7+ 真正校验的那一层，不能关。v1（jar 签名）在
                // minSdk 24 下装不了更老的系统，AGP 会自己跳过——实测 `apksigner -v`
                // 就是 "v1 scheme: false / v2: true / v3: true"，所以这里不写 v1，
                // 写了也只是看着像生效了。v3 顺带开，成本为零，换 key 时才有回滚余地。
                enableV1Signing = false
                enableV2Signing = true
                enableV3Signing = true
            }
        }
    }

    buildTypes {
        debug {
            // 见上方注释：debug 和 release 必须同 key，否则换包要卸载。
            if (signingReady) signingConfig = signingConfigs.getByName("feihe")
        }
        release {
            isMinifyEnabled = false
            if (signingReady) signingConfig = signingConfigs.getByName("feihe")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    // AGP 默认会把 assets 下的文件再压缩一遍（zip deflate）。ONNX / 词典二进制一旦被
    // 压缩，AssetManager 就拿不到「连续的文件描述符」，sherpa-onnx 的原生层只能把
    // 它整个解压到堆内存再读——79 MB 的模型冷启动会慢一倍，还会多占一份内存。
    // 加进这里之后是 stored（不压缩），原生层可以直接 mmap。
    //
    // `.bin` 是给飞鹤自己的词库（base.bin）留的，同一个道理。
    androidResources {
        noCompress += listOf("onnx", "bin", "fst")
    }

    // **必须保留默认目录。**
    //
    // 以前写 `jniLibs.srcDir(rustJniLibs)`，是覆盖语义——等于把「默认的
    // `src/main/jniLibs`」从源集合里摘掉了，于是放在那儿的 sherpa-onnx 四个原生库
    // （libsherpa-onnx-jni.so / libonnxruntime.so …）一个都打不进 APK。
    //
    // 表现是运行期 `dlopen failed: library "libsherpa-onnx-jni.so" not found`——
    // 报错说的是「找不到库」，很容易让人以为是抓取脚本没跑、文件缺失，
    // 而实际上文件一直在 `src/main/jniLibs/arm64-v8a/` 里躺着，只是构建时被忽略了。
    val jniSrc = sourceSets.getByName("main").jniLibs
    jniSrc.setSrcDirs(listOf(rustJniLibs.get().asFile, file("src/main/jniLibs")))

    kotlinOptions {
        jvmTarget = "17"
    }
}

// 每个变体在打包前都要先把 .so 准备好。
tasks.named("preBuild").configure { dependsOn(syncRustLib) }

/**
 * `android/jni/Cargo.toml` 的 version 必须跟 APK 版本一致。
 *
 * 那个 crate 自成 workspace（空的 `[workspace]`），没法用 `version.workspace = true`
 * 继承根的版本，只能手抄。手抄必然漂：它曾在 0.3.21 停了好几个版本，编译日志打出
 * `feihe-android v0.3.21` 而 APK 是 0.3.26，排查时被误当成「在跑旧代码」。
 *
 * 放在 `preBuild` 之前跑，漂了直接构建失败，不让人对着错版本号查半天。
 */
val checkJniVersion by tasks.registering {
    val rootToml = rootProject.file("../Cargo.toml")
    val jniToml = rootProject.file("jni/Cargo.toml")
    doLast {
        fun ver(f: File): String =
            Regex("""(?m)^version\s*=\s*"([0-9]+\.[0-9]+\.[0-9]+)"""")
                .find(f.readText())?.groupValues?.get(1)
                ?: throw GradleException("读不到 ${f.path} 里的 version")
        val a = ver(rootToml)
        val b = ver(jniToml)
        if (a != b) throw GradleException(
            "版本号不一致：根 Cargo.toml=$a，android/jni/Cargo.toml=$b。" +
                "改 jni/Cargo.toml 的 version 对齐（它自成 workspace，不能继承）。",
        )
    }
}
tasks.named("preBuild").configure { dependsOn(checkJniVersion) }

dependencies {
    implementation("androidx.core:core-ktx:1.13.1")

    // 句末标点这类纯逻辑不碰 Android API，跑普通 JVM 单测就够了，
    // 不需要 Robolectric / 真机。
    testImplementation("junit:junit:4.13.2")
}

// 缺密钥库时 `assembleRelease` 不会报错，它会安安静静产出一个 **unsigned** APK。
// 那个 APK 装不上，而错误暴露在 adb 或者用户手机上，离原因很远。宁可在构建时就失败。
tasks.matching { it.name == "assembleRelease" }.configureEach {
    doFirst {
        if (!signingReady) {
            throw GradleException(
                "缺少编译用签名：android/keystore/keystore.properties 或它指向的 .p12 不存在。" +
                    "重建方法见 docs/Android-方案.md §12.6。"
            )
        }
    }
}
