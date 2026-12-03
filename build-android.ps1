# Builds Dancord for Android without Gradle: target\android\dancord.apk, for phones (arm64) and emulators (x86_64),
# signed with a local key kept outside the repo (%LOCALAPPDATA%\dancord-android). Needs the Android SDK (with an NDK and
# build tools), a JDK, cargo-ndk, and the Rust targets aarch64-linux-android and x86_64-linux-android.
# Usage: .\build-android.ps1 [-Emulator] [-Install]
#   -Emulator  x86_64 only: quicker, for the emulator
#   -Install   install on the connected phone or running emulator (adb) and start it
param([switch]$Emulator, [switch]$Install)
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

# tools report progress on stderr: judged by their exit code, not by what they print
function Invoke-Checked([scriptblock]$Cmd) { $ErrorActionPreference = "Continue"; & $Cmd; if ($LASTEXITCODE -ne 0) { throw "failed: $Cmd" } }
# the highest version in a folder of versions: 29.0.14206865, 37.0.0, android-36 (a leading name and any -rc tail ignored)
function Newest($dir) {
    (Get-ChildItem $dir -Directory | Sort-Object { $v = ($_.Name -replace '^\D+', '') -replace '[^\d.].*$', ''; [version]$(if ($v -match '\.') { $v } else { "$v.0" }) } |
        Select-Object -Last 1).FullName
}

$sdk = if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { "$env:LOCALAPPDATA\Android\Sdk" }
$env:ANDROID_HOME = $sdk
$env:ANDROID_NDK_HOME = Newest "$sdk\ndk"
if (-not $env:JAVA_HOME) { $env:JAVA_HOME = "$env:LOCALAPPDATA\Programs\jdk17" }
$tools = Newest "$sdk\build-tools"
$platform = Newest "$sdk\platforms"

$out = "target\android"
if (Test-Path $out) { Remove-Item -Recurse -Force $out }
New-Item -ItemType Directory -Force "$out\res", "$out\lib" | Out-Null

# 1. the app: src/lib.rs as libdancord.so, one per ABI (cargo-ndk puts them in lib\<abi>\)
$abis = if ($Emulator) { @("x86_64") } else { @("arm64-v8a", "x86_64") }
$targets = $abis | ForEach-Object { "-t"; $_ }
# --link-libcxx-shared: openh264 is C++, so its runtime (libc++_shared.so) goes along
Invoke-Checked { cargo ndk @targets -P 26 --link-libcxx-shared -o "$out\lib" rustc --lib --release --crate-type cdylib }

# 2. resources: the theme, and the launcher icons drawn by the same code as the desktop's
Copy-Item -Recurse android\res\* "$out\res"
Invoke-Checked { cargo run --quiet --release --example android_icon -- "$out\res" }

# 3. the APK: manifest and resources (aapt2), the version from Cargo.toml
$m = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "(\d+)\.(\d+)\.(\d+)"')
$name = "$($m.Groups[1]).$($m.Groups[2]).$($m.Groups[3])"
$code = [int]$m.Groups[1].Value * 10000 + [int]$m.Groups[2].Value * 100 + [int]$m.Groups[3].Value
Invoke-Checked { & "$tools\aapt2.exe" compile --dir "$out\res" -o "$out\res.zip" }
# target 34: Android 15+ draws apps targeting 35+ under the system bars, whose size winit can't tell us
Invoke-Checked { & "$tools\aapt2.exe" link -o "$out\base.apk" -I "$platform\android.jar" --manifest android\AndroidManifest.xml `
    --min-sdk-version 26 --target-sdk-version 34 --version-code $code --version-name $name "$out\res.zip" }

# 4. the libraries, stored uncompressed (Android maps them straight from the APK: nothing to unpack, faster start)
# (the JDK's jar -0 stores them; .NET's "NoCompression" still writes deflate, which Android refuses to map)
Invoke-Checked { & "$env:JAVA_HOME\bin\jar.exe" --update --no-compress --no-manifest --file "$out\base.apk" -C $out lib }

# 5. align (.so files to 16 KB pages, as Android 15+ wants) and sign
Invoke-Checked { & "$tools\zipalign.exe" -f -P 16 4 "$out\base.apk" "$out\aligned.apk" }
# The signing key and its password live outside the repo, never in it; both are read from files, so the password is
# never on a command line either.
$keys = "$env:LOCALAPPDATA\dancord-android"
$ks = "$keys\dancord.keystore"
$pw = "$keys\keystore-password"
$keytool = "$env:JAVA_HOME\bin\keytool.exe"
function New-Password { $b = New-Object byte[] 24; [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($b); [Convert]::ToBase64String($b) -replace '[+/=]', 'x' }
New-Item -ItemType Directory -Force $keys | Out-Null
if (-not (Test-Path $ks)) { # made once: every build is signed the same, so new builds install over old ones
    Set-Content -NoNewline -Encoding ascii $pw (New-Password)
    Invoke-Checked { & $keytool -genkeypair -keystore $ks -storetype PKCS12 -storepass:file $pw -alias dancord `
        -keyalg RSA -keysize 3072 -validity 10000 -dname "CN=Dancord" }
} elseif (-not (Test-Path $pw)) { # a key from before passwords were kept here: its old password was public, so a new one
    $old = "$keys\keystore-password.old"
    Set-Content -NoNewline -Encoding ascii $old "dancord"
    Set-Content -NoNewline -Encoding ascii $pw (New-Password)
    try { Invoke-Checked { & $keytool -storepasswd -keystore $ks -storepass:file $old -new:file $pw } }
    catch { Remove-Item $pw; throw } finally { Remove-Item $old }
}
Invoke-Checked { & "$tools\apksigner.bat" sign --ks $ks --ks-pass "file:$pw" --out "$out\dancord.apk" "$out\aligned.apk" }
$size = [math]::Round((Get-Item "$out\dancord.apk").Length / 1MB, 1)
Write-Host "Built $out\dancord.apk ($name, $($abis -join ', '), $size MB)"

if ($Install) {
    $adb = "$sdk\platform-tools\adb.exe"
    Invoke-Checked { & $adb install -r "$out\dancord.apk" }
    Invoke-Checked { & $adb shell am start -n io.github.varmite.dancord/android.app.NativeActivity }
}
