$ErrorActionPreference = "Stop"

$env:PATH = "$HOME\.cargo\bin;$env:PATH"

# Resolve Android SDK & NDK dynamically (portable across machines)
$sdk = if ($env:ANDROID_HOME) { $env:ANDROID_HOME } elseif ($env:ANDROID_SDK_ROOT) { $env:ANDROID_SDK_ROOT } else { "$env:LOCALAPPDATA\Android\Sdk" }
if (-not (Test-Path $sdk)) {
    throw "Android SDK not found at '$sdk'. Set ANDROID_HOME or install Android SDK."
}
$env:ANDROID_HOME = $sdk

$ndkDir = Get-ChildItem "$sdk\ndk" -Directory -ErrorAction SilentlyContinue | Sort-Object Name -Descending | Select-Object -First 1
if (-not $ndkDir) {
    throw "Android NDK not found under '$sdk\ndk'. Install NDK via sdkmanager."
}
$ndkBin = "$($ndkDir.FullName)\toolchains\llvm\prebuilt\windows-x86_64\bin"

# Auto-generate gitignored local configs so clones build with zero manual path edits
New-Item -ItemType Directory -Force -Path ".cargo" | Out-Null
$arm64Linker = ("$ndkBin\aarch64-linux-android29-clang.cmd").Replace("\", "\\")
$armv7Linker = ("$ndkBin\armv7a-linux-androideabi29-clang.cmd").Replace("\", "\\")
@"
[target.aarch64-linux-android]
linker = "$arm64Linker"

[target.armv7-linux-androideabi]
linker = "$armv7Linker"
"@ | Set-Content -Encoding UTF8 ".cargo\config.toml"

$escapedSdk = $sdk.Replace("\", "\\").Replace(":", "\:")
"sdk.dir=$escapedSdk" | Set-Content -Encoding UTF8 "android\local.properties"

# Find Gradle (PATH or local Gradle install)
$gradleCmd = Get-Command gradle -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source
if (-not $gradleCmd) {
    $gradleCmd = Get-ChildItem "$env:LOCALAPPDATA\Gradle\*\bin\gradle.bat" -ErrorAction SilentlyContinue | Sort-Object FullName -Descending | Select-Object -First 1 -ExpandProperty FullName
}
if (-not $gradleCmd) {
    throw "Gradle not found in PATH or $env:LOCALAPPDATA\Gradle."
}

Write-Host "=== 1/4 Building Rust PC (flaccast-pc.exe) ===" -ForegroundColor Cyan
$sep = [char]0x1F
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$($PWD.Path)=/src$sep--remap-path-prefix=$HOME=/home$sep-Clink-arg=/DEBUG:NONE"
cargo build -p flaccast-pc --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
# Clear MSVC-only linker flag before Android cross-compilation
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$($PWD.Path)=/src$sep--remap-path-prefix=$HOME=/home"

Write-Host "=== 2/4 Cross-compiling Rust Android JNI (arm64-v8a & armeabi-v7a) ===" -ForegroundColor Cyan
cargo build -p flaccast-android --target aarch64-linux-android --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo build -p flaccast-android --target armv7-linux-androideabi --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

New-Item -ItemType Directory -Force -Path "android\app\src\main\jniLibs\arm64-v8a" | Out-Null
New-Item -ItemType Directory -Force -Path "android\app\src\main\jniLibs\armeabi-v7a" | Out-Null
Copy-Item -Force "target\aarch64-linux-android\release\libflaccast_android.so" "android\app\src\main\jniLibs\arm64-v8a\libflaccast_android.so"
Copy-Item -Force "target\armv7-linux-androideabi\release\libflaccast_android.so" "android\app\src\main\jniLibs\armeabi-v7a\libflaccast_android.so"

Write-Host "=== 3/4 Building Android APK (Gradle Release) ===" -ForegroundColor Cyan
Push-Location android
try {
    & $gradleCmd assembleRelease --no-daemon
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally {
    Pop-Location
}

Write-Host "=== 4/4 Packaging compiled outputs into dist\ ===" -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path "dist" | Out-Null
$running = Get-Process -Name "flaccast-pc" -ErrorAction SilentlyContinue
if ($running) {
    Write-Host "WARNING: flaccast-pc.exe is running (PID $($running.Id)), writing dist\flaccast-pc-new.exe" -ForegroundColor Yellow
    Copy-Item -Force "target\release\flaccast-pc.exe" "dist\flaccast-pc-new.exe"
} else {
    Copy-Item -Force "target\release\flaccast-pc.exe" "dist\flaccast-pc.exe"
}
Copy-Item -Force "android\app\build\outputs\apk\release\app-release.apk" "dist\FlacCast-Android.apk"

Write-Host "DONE!" -ForegroundColor Green
Get-ChildItem dist | Format-Table Name, Length, LastWriteTime
