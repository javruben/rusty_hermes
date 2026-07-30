use cmake::Config;
use std::collections::HashSet;
use std::env;
use std::path::PathBuf;

fn main() {
    let hermes_src_dir = "hermes";
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let hermes_src = manifest_dir.join(hermes_src_dir);
    let target = env::var("TARGET").unwrap_or_default();
    let is_ios = target.contains("apple-ios");
    let is_android = target.contains("android");

    println!("cargo:rerun-if-changed=src/binding.cc");
    println!("cargo:rerun-if-changed=src/binding.hpp");
    println!("cargo:rerun-if-changed={}/", hermes_src_dir);

    // Build Hermes via cmake, targeting hermesvm_a (static VM with compiler).
    // All libraries are built as static archives.
    let mut cmake_cfg = Config::new(hermes_src_dir);
    cmake_cfg
        .build_target("hermesvm_a")
        .configure_arg("-G Ninja")
        .define("HERMES_ENABLE_EH_RTTI", "ON")
        .define("BUILD_SHARED_LIBS", "OFF")
        .define("HERMES_BUILD_SHARED_JSI", "OFF")
        .define("HERMES_BUILD_APPLE_FRAMEWORK", "OFF");

    // iOS cross-compile: set CMake toolchain to use the iOS SDK
    if is_ios {
        // First, we need a host hermesc to compile bytecode extensions.
        // Build it for the host platform if not already available.
        let host_hermesc = build_host_hermesc(&hermes_src);

        cmake_cfg
            .define("CMAKE_SYSTEM_NAME", "iOS")
            .define("CMAKE_OSX_DEPLOYMENT_TARGET", "16.0")
            // Point to host hermesc for bytecode compilation during cross-build
            .define("IMPORT_HOST_COMPILERS", &host_hermesc)
            // Don't build CLI tools for iOS target (they fail with MACOSX_BUNDLE install errors)
            .define("HERMES_ENABLE_TOOLS", "OFF")
            // Don't build test suite for iOS target
            .define("HERMES_ENABLE_TEST_SUITE", "OFF");

        if target.contains("aarch64-apple-ios-sim") {
            cmake_cfg.define("CMAKE_OSX_SYSROOT", "iphonesimulator");
            cmake_cfg.define("CMAKE_OSX_ARCHITECTURES", "arm64");
        } else if target.contains("x86_64-apple-ios") {
            cmake_cfg.define("CMAKE_OSX_SYSROOT", "iphonesimulator");
            cmake_cfg.define("CMAKE_OSX_ARCHITECTURES", "x86_64");
        } else {
            // aarch64-apple-ios (device)
            cmake_cfg.define("CMAKE_OSX_SYSROOT", "iphoneos");
            cmake_cfg.define("CMAKE_OSX_ARCHITECTURES", "arm64");
        }
        // Hermes needs ICU on iOS — use the platform ICU (CoreFoundation)
        cmake_cfg.define("HERMES_UNICODE_IMPL", "CF");
    }

    // Android cross-compile: use NDK toolchain, UNICODE_LITE (no ICU), host hermesc
    if is_android {
        let host_hermesc = build_host_hermesc(&hermes_src);

        // Find Android NDK — check env vars then well-known paths
        let ndk_home = env::var("ANDROID_NDK_HOME")
            .or_else(|_| env::var("NDK_HOME"))
            .unwrap_or_else(|_| {
                // Try well-known macOS SDK path
                let sdk_ndk = format!(
                    "{}/Library/Android/sdk/ndk",
                    env::var("HOME").unwrap_or_default()
                );
                if let Ok(entries) = std::fs::read_dir(&sdk_ndk) {
                    // Pick the highest version NDK directory
                    let mut versions: Vec<String> = entries
                        .flatten()
                        .filter_map(|e| {
                            if e.path().is_dir() {
                                e.file_name().to_str().map(|s| s.to_string())
                            } else {
                                None
                            }
                        })
                        .collect();
                    versions.sort();
                    if let Some(v) = versions.last() {
                        return format!("{}/{}", sdk_ndk, v);
                    }
                }
                panic!("Cannot find Android NDK. Set ANDROID_NDK_HOME.");
            });

        let toolchain_file = format!("{}/build/cmake/android.toolchain.cmake", ndk_home);
        assert!(
            std::path::Path::new(&toolchain_file).exists(),
            "NDK toolchain file not found at {}",
            toolchain_file
        );

        cmake_cfg
            .define("CMAKE_TOOLCHAIN_FILE", &toolchain_file)
            .define("ANDROID_ABI", "arm64-v8a")
            .define("ANDROID_PLATFORM", "android-24")
            // UNICODE_LITE eliminates ICU dependency entirely — Unicode
            // normalization/case-folding become no-ops, acceptable for a JS engine
            .define("HERMES_UNICODE_LITE", "ON")
            // Host hermesc for bytecode compilation during cross-build
            .define("IMPORT_HOST_COMPILERS", &host_hermesc)
            // Don't build CLI tools or test suite for Android target
            .define("HERMES_ENABLE_TOOLS", "OFF")
            .define("HERMES_ENABLE_TEST_SUITE", "OFF");
    }

    let hermes_build = cmake_cfg.build();

    let hermes_build_dir = format!("{}/build", hermes_build.display());

    // Expose the build directory to dependent crates via DEP_HERMES_BUILD_DIR.
    println!("cargo:build_dir={}", hermes_build_dir);

    // Compile our C++ binding layer with the cc crate.
    let mut cc_build = cc::Build::new();
    cc_build
        .cpp(true)
        .file("src/binding.cc")
        .include(hermes_src.join("API"))
        .include(hermes_src.join("API/jsi"))
        .include(hermes_src.join("public"))
        .include("src")
        .flag("-std=c++17")
        .flag("-fexceptions")
        .flag("-frtti");

    // iOS: set deployment target and SDK for cc crate
    if is_ios {
        if target.contains("sim") || target.contains("x86_64") {
            let sdk_path = std::process::Command::new("xcrun")
                .args(["--sdk", "iphonesimulator", "--show-sdk-path"])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .unwrap_or_default();
            let sdk_path = sdk_path.trim();
            cc_build.flag(&format!("-isysroot{}", sdk_path));
            cc_build.flag("-miphonesimulator-version-min=16.0");
        } else {
            let sdk_path = std::process::Command::new("xcrun")
                .args(["--sdk", "iphoneos", "--show-sdk-path"])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .unwrap_or_default();
            let sdk_path = sdk_path.trim();
            cc_build.flag(&format!("-isysroot{}", sdk_path));
            cc_build.flag("-miphoneos-version-min=16.0");
        }
        cc_build.flag("-target");
        if target.contains("aarch64-apple-ios-sim") {
            cc_build.flag("arm64-apple-ios16.0-simulator");
        } else if target.contains("x86_64-apple-ios") {
            cc_build.flag("x86_64-apple-ios16.0-simulator");
        } else {
            cc_build.flag("arm64-apple-ios16.0");
        }
    }

    // Android: the NDK sysroot and target are handled by the CC_<target> env vars
    // set by cargo config / the user. No special flags needed in the cc crate
    // since the NDK clang is already a cross-compiler.

    cc_build.compile("hermes_binding");

    // Discover and link all static libraries produced by the Hermes build.
    // Static archives don't embed transitive dependencies, so we need to link
    // every .a file that CMake produced (the linker discards unused symbols).
    let build_path = PathBuf::from(&hermes_build_dir);
    let mut search_dirs = HashSet::new();

    for entry in walkdir(&build_path) {
        if let Some(ext) = entry.extension() {
            if ext == "a" {
                let dir = entry.parent().unwrap();
                if search_dirs.insert(dir.to_path_buf()) {
                    println!("cargo:rustc-link-search=native={}", dir.display());
                }
                // Strip the "lib" prefix and ".a" suffix to get the link name.
                let stem = entry.file_stem().unwrap().to_str().unwrap();
                let name = stem.strip_prefix("lib").unwrap_or(stem);
                println!("cargo:rustc-link-lib=static={}", name);
            }
        }
    }

    // Link system libraries.
    // iOS and macOS both use libc++ and CoreFoundation for Hermes Unicode.
    // Note: cfg!(target_os) checks the HOST, not the cross-compile target.
    // We must use the TARGET env var for correct cross-compilation.
    let is_apple_target = target.contains("apple");
    if is_apple_target {
        println!("cargo:rustc-link-lib=c++");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
    } else if is_android {
        // Android NDK uses libc++ (static or shared). Static avoids runtime dependency.
        // UNICODE_LITE means no ICU dependency at all.
        println!("cargo:rustc-link-lib=c++_static");
        println!("cargo:rustc-link-lib=c++abi");
    } else {
        println!("cargo:rustc-link-lib=stdc++");
        // Hermes's Unicode support (PlatformUnicodeICU) uses ICU on Linux.
        println!("cargo:rustc-link-lib=icuuc");
        println!("cargo:rustc-link-lib=icui18n");
        println!("cargo:rustc-link-lib=icudata");
    }
}

/// Build hermesc for the host platform. Returns the path to the
/// ImportHermesc.cmake file that CMake needs for cross-compilation.
///
/// Hermes's build system needs hermesc (a bytecode compiler) at build time
/// to compile the extensions bytecode. When cross-compiling for iOS, we
/// can't run an iOS binary on the host, so we build hermesc for the host
/// first and then tell the iOS CMake build where to find it.
fn build_host_hermesc(hermes_src: &std::path::Path) -> PathBuf {
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let host_build_dir = out_dir.join("host-hermesc-build");
    let host_install_dir = out_dir.join("host-hermesc");

    // Check if already built
    let import_cmake = host_install_dir.join("ImportHermesc.cmake");
    if import_cmake.exists() {
        return import_cmake;
    }

    // The install marker (import_cmake) is absent, so we must (re)build
    // hermesc. Any pre-existing host_build_dir here is stale: a partial/failed
    // configure from a previous run, or — crucially — a build dir carried in
    // when the rust/target cache was preserved or seeded from a DIFFERENT
    // worktree. CMakeCache.txt bakes in the absolute path of the directory
    // where it was first created; reconfiguring over a moved/copied cache makes
    // CMake abort ("current CMakeCache.txt directory is different than the
    // directory where CMakeCache.txt was created"), which poisons the
    // CheckAtomic try-compile and fails the whole iOS cross-compile with the
    // misleading "Host compiler appears to require libatomic, but cannot find
    // it" error. Wipe it so the configure below is always hermetic and
    // deterministic regardless of any preserved/seeded target cache. (1054.)
    if host_build_dir.exists() {
        std::fs::remove_dir_all(&host_build_dir).unwrap();
    }
    std::fs::create_dir_all(&host_build_dir).unwrap();
    std::fs::create_dir_all(&host_install_dir).unwrap();

    // 1047 device-FFI fix v3: resolve the macOS host SDK path so the host
    // hermesc build targets macOS (not the ambient iOS SDKROOT) while Boost's
    // cmake bitness math still has a valid SDK to read.
    //
    // 1806 (2026-07-30): this MUST be gated on the HOST being macOS. As written
    // it ran unconditionally, and `build_host_hermesc` is called on every path
    // — including the `aarch64-linux-android` cross build. On a Linux build host
    // there is no `xcrun`, so the `.expect()` below panicked and Android failed
    // on EVERY 4-hourly release run:
    //
    //     thread 'main' panicked at libhermes-sys/build.rs:262:
    //     xcrun --show-sdk-path --sdk macosx failed for host hermesc
    //
    // i.e. a fix authored for iOS-on-Mac broke Android-on-Linux. Per the note at
    // the top of this file, `cfg!(target_os)` in a build script reports the HOST,
    // which is exactly the question being asked here.
    //
    // Do NOT "fix" this by deleting the macOS handling — that only inverts the
    // breakage (Android builds, iOS cross-build regresses to the ambient-iOS-
    // SDKROOT failure this block exists to prevent). Gate it, keep both.
    let is_macos_host = cfg!(target_os = "macos");
    let macos_sdk: Option<String> = if is_macos_host {
        Some(
            std::process::Command::new("xcrun")
                .args(["--show-sdk-path", "--sdk", "macosx"])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                // Still fatal ON A MAC: a Mac with no macOS SDK cannot build the
                // host bytecode compiler, and failing loud beats a silent
                // mistarget.
                .expect("xcrun --show-sdk-path --sdk macosx failed for host hermesc"),
        )
    } else {
        // Linux/other host: build host hermesc with the native toolchain. There
        // is no Apple SDK to point at and none is needed.
        None
    };

    // Configure for host — only build hermesc
    let mut configure = std::process::Command::new("cmake");
    configure.current_dir(&host_build_dir);
    if let Some(sdk) = macos_sdk.as_deref() {
        configure
            .env_remove("IPHONEOS_DEPLOYMENT_TARGET")
            .env("SDKROOT", sdk)
            .env("MACOSX_DEPLOYMENT_TARGET", "13.0");
    }
    let mut configure_args: Vec<String> = vec![
        hermes_src.to_str().unwrap().to_string(),
        "-G".to_string(),
        "Ninja".to_string(),
        "-DCMAKE_BUILD_TYPE=Release".to_string(),
        format!("-DCMAKE_INSTALL_PREFIX={}", host_install_dir.display()),
        "-DHERMES_BUILD_SHARED_JSI=OFF".to_string(),
        "-DBUILD_SHARED_LIBS=OFF".to_string(),
        "-DHERMES_BUILD_APPLE_FRAMEWORK=OFF".to_string(),
        "-DHERMES_ENABLE_EH_RTTI=ON".to_string(),
    ];
    if is_macos_host {
        // 1047 device-FFI fix: force HOST macOS SDK/arch so the ambient
        // iOS SDKROOT (set by setup-ios-env.sh during the Step-6 cross
        // build) does not make the host bytecode compiler target iOS and
        // fail linking macOS CoreFoundation. Explicit CMAKE_OSX_SYSROOT
        // overrides the env SDKROOT.
        configure_args.push("-DCMAKE_OSX_SYSROOT=macosx".to_string());
        configure_args.push("-DCMAKE_OSX_ARCHITECTURES=arm64".to_string());
    }
    let status = configure
        .args(&configure_args)
        .status()
        .expect("Failed to run cmake for host hermesc");
    assert!(status.success(), "cmake configure for host hermesc failed");

    // Build hermesc (and shermes if available)
    let mut build = std::process::Command::new("cmake");
    if let Some(sdk) = macos_sdk.as_deref() {
        build
            .env_remove("IPHONEOS_DEPLOYMENT_TARGET")
            .env("SDKROOT", sdk)
            .env("MACOSX_DEPLOYMENT_TARGET", "13.0");
    }
    let status = build
        .args([
            "--build", host_build_dir.to_str().unwrap(),
            "--target", "hermesc",
            "--config", "Release",
            "--parallel", "16",
        ])
        .status()
        .expect("Failed to build host hermesc");
    assert!(status.success(), "cmake build hermesc failed");

    // Try to build shermes (may not exist in all Hermes versions)
    let _ = std::process::Command::new("cmake")
        .args([
            "--build", host_build_dir.to_str().unwrap(),
            "--target", "shermes",
            "--config", "Release",
            "--parallel", "16",
        ])
        .status();

    // Create the ImportHostCompilers.cmake file that the cross-build expects.
    // Hermes's CMake files include this and look for `imported-hermesc` and
    // `imported-shermes` targets. shermes may not exist in all Hermes versions
    // so we only define it if the binary was built.
    let hermesc_path = host_build_dir.join("bin/hermesc");
    let shermes_path = host_build_dir.join("bin/shermes");

    let mut cmake_content = format!(
        r#"# Auto-generated by libhermes-sys build.rs for cross-compilation
if(NOT TARGET imported-hermesc)
  add_executable(imported-hermesc IMPORTED GLOBAL)
  set_target_properties(imported-hermesc PROPERTIES IMPORTED_LOCATION "{}")
endif()
"#,
        hermesc_path.display()
    );

    if shermes_path.exists() {
        cmake_content += &format!(
            r#"
if(NOT TARGET imported-shermes)
  add_executable(imported-shermes IMPORTED GLOBAL)
  set_target_properties(imported-shermes PROPERTIES IMPORTED_LOCATION "{}")
endif()
"#,
            shermes_path.display()
        );
    }

    std::fs::write(&import_cmake, cmake_content).unwrap();

    import_cmake
}

/// Recursively walk a directory and yield all file paths.
fn walkdir(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(walkdir(&path));
            } else {
                files.push(path);
            }
        }
    }
    files
}
