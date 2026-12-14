# Builds Dancord locally and publishes it as a GitHub release with the next version number.
# Usage: .\release.ps1 [patch|minor|major]   (default: patch, e.g. 0.1.0 -> 0.1.1)
# Needs: the GitHub CLI, logged in (winget install GitHub.cli; gh auth login).
param([ValidateSet("patch", "minor", "major")] [string]$Bump = "patch")
$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

function Invoke-Checked([scriptblock]$Cmd) { & $Cmd; if ($LASTEXITCODE -ne 0) { throw "failed: $Cmd" } }

if (-not (Get-Command gh -ErrorAction SilentlyContinue)) { throw "GitHub CLI missing: winget install GitHub.cli, then gh auth login" }
$iscc = (Get-Command ISCC -ErrorAction SilentlyContinue).Source
if (-not $iscc) { $iscc = @("$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1 }
if (-not $iscc) { throw "Inno Setup missing: winget install JRSoftware.InnoSetup" }
if (git status --porcelain) { throw "Uncommitted changes: commit them first, so the release matches a commit." }

# Cargo.toml's version is the source of truth: bump it, the tag follows.
$toml = [IO.File]::ReadAllText("$PSScriptRoot\Cargo.toml")
$m = [regex]::Match($toml, '(?m)^version = "(\d+)\.(\d+)\.(\d+)"')
if (-not $m.Success) { throw "No version line in Cargo.toml" }
$maj, $min, $pat = [int]$m.Groups[1].Value, [int]$m.Groups[2].Value, [int]$m.Groups[3].Value
switch ($Bump) { "major" { $maj++; $min = 0; $pat = 0 } "minor" { $min++; $pat = 0 } "patch" { $pat++ } }
$version = "$maj.$min.$pat"
$tag = "v$version"
if (git tag --list $tag) { throw "Tag $tag already exists" }

$toml = $toml.Remove($m.Index, $m.Length).Insert($m.Index, "version = `"$version`"")
[IO.File]::WriteAllText("$PSScriptRoot\Cargo.toml", $toml, (New-Object Text.UTF8Encoding $false)) # no BOM
try {
    Invoke-Checked { cargo test --profile quick --lib }
    Invoke-Checked { cargo build --release }
    Invoke-Checked { & $iscc /Q "/DVersion=$version" "/Fdancord-$tag-setup" installer.iss } # the installer people download
} catch {
    git checkout -- Cargo.toml Cargo.lock # build failed: leave the repo as it was
    throw
}

$asset = "target\release\dancord-$tag-setup.exe"

Invoke-Checked { git commit -am "Release $tag" }
Invoke-Checked { git tag $tag }
Invoke-Checked { git push origin HEAD $tag }
Invoke-Checked { gh release create $tag $asset --title "Dancord $tag" --generate-notes }
Write-Host "Released $tag"
