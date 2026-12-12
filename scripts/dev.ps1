[CmdletBinding()]
param(
   [switch]$Release,
   [switch]$SkipBuild,
   [switch]$NoLaunch,
   [switch]$Test,
   [switch]$Desktop,
   [switch]$NoRuntime,
   [string]$HotReload,
   [string]$Eval,
   [switch]$Logs,
   [switch]$Ops,
   [switch]$Events,
   [switch]$Tree,
   [switch]$Clear,
   [switch]$Sigscan,
   [Parameter(Position = 0)]
   [string]$Arg,
   [Parameter(Position = 1, ValueFromRemainingArguments = $true)]
   [string[]]$Rest
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$TargetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $RepoRoot "target" }

function Find-Esbuild {
   if ($env:ESBUILD -and (Test-Path $env:ESBUILD)) { return $env:ESBUILD }
   $candidates = @(
      "$env:APPDATA\npm\node_modules\wrangler\node_modules\@esbuild\win32-x64\esbuild.exe",
      "$env:APPDATA\npm\node_modules\esbuild\esbuild.exe"
   )
   foreach ($c in $candidates) {
      if (Test-Path $c) { return $c }
   }
   $cmd = Get-Command esbuild -ErrorAction SilentlyContinue
   if ($cmd) { return $cmd.Source }
   throw "esbuild not found; set `$env:ESBUILD"
}

# Desktop's shell is always on, so it wants the per-start token it writes
# beside its plugins.
function Get-DebugHeaders {
   $tokenFile = Join-Path $env:LOCALAPPDATA "DiscordPhoenix\sunbird\debug-shell-token"
   if (-not (Test-Path $tokenFile)) { return @{} }
   @{ "X-Sunbird-Token" = (Get-Content $tokenFile -Raw).Trim() }
}

function Invoke-DebugGet([string]$Path) {
   Invoke-RestMethod -Uri "http://127.0.0.1:4242$Path" -Headers (Get-DebugHeaders)
}

function Invoke-DebugPost([string]$Path, [string]$Body = "", [string]$ContentType = "text/plain") {
   Invoke-RestMethod -Uri "http://127.0.0.1:4242$Path" -Method Post -Body $Body -ContentType $ContentType -Headers (Get-DebugHeaders)
}

# Fast host unit tests
if ($Test) {
   Push-Location $RepoRoot
   try {
      $env:CARGO_TARGET_DIR = $TargetDir
      cargo +stable-x86_64-pc-windows-gnu test -p phoenix-ui-desktop -p phoenix-updater
      exit $LASTEXITCODE
   } finally {
      Pop-Location
   }
}

# Remote debug shell commands
if ($Clear) {
   Invoke-DebugPost "/clear" | ConvertTo-Json -Depth 4
   exit 0
}
if ($Logs) {
   Invoke-DebugGet "/logs"
   exit 0
}
if ($Sigscan) {
   $tools = Join-Path (Split-Path $TargetDir -Parent) "wintools"
   if (Test-Path $tools) { $env:PATH = "$tools;$env:PATH" }
   $env:CARGO_TARGET_DIR = $TargetDir
   & cargo +stable-x86_64-pc-windows-gnu build -q --release -p sigscan
   if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
   $exe = Join-Path $env:LOCALAPPDATA "DiscordPhoenix\app\Discord.exe"
   $sigscanArgs = @($exe)
   if ($Arg) { $sigscanArgs += $Arg }
   if ($Rest) { $sigscanArgs += $Rest }
   & (Join-Path $TargetDir "release\sigscan.exe") @sigscanArgs
   exit $LASTEXITCODE
}
if ($Eval) {
   Invoke-DebugPost "/eval" $Eval
   exit 0
}
if ($Ops) {
   $q = if ($Arg) { "?match=$([uri]::EscapeDataString($Arg))" } else { "" }
   Invoke-DebugGet "/ops$q" | ConvertTo-Json -Depth 12
   exit 0
}
if ($Events) {
   $q = if ($Arg) { "?match=$([uri]::EscapeDataString($Arg))" } else { "" }
   Invoke-DebugGet "/events$q" | ConvertTo-Json -Depth 12
   exit 0
}
if ($Tree) {
   $p = if ($Arg) { "/tree/$Arg" } else { "/tree" }
   Invoke-DebugGet $p | ConvertTo-Json -Depth 16
   exit 0
}

# Sub-second plugin hot-reload via Remote Debug Shell
if ($HotReload) {
   $entry = Join-Path $RepoRoot "plugins\$HotReload\src\index.ts"
   if (-not (Test-Path $entry)) { throw "Plugin entry not found: $entry" }
   $esbuild = Find-Esbuild
   $tmp = Join-Path ([System.IO.Path]::GetTempPath()) "phoenix-hot-$HotReload.js"
   try {
      $headerLines = Get-Content $entry | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne "" }
      $banner = @()
      foreach ($line in $headerLines) {
         if ($line.StartsWith("//")) { $banner += $line } else { break }
      }
      & $esbuild $entry --bundle --format=iife --target=es2020 --outfile=$tmp
      if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
      $body = [System.IO.File]::ReadAllText($tmp)
      if ($banner.Count -gt 0) {
         $body = ($banner -join "`n") + "`n" + $body
      }
      $resp = Invoke-RestMethod -Uri "http://127.0.0.1:4242/plugins/$HotReload" -Method Put -Body ([System.Text.Encoding]::UTF8.GetBytes($body)) -ContentType "text/javascript; charset=utf-8" -Headers (Get-DebugHeaders)
      Write-Host "Hot-reloaded $HotReload`: $($resp | ConvertTo-Json -Compress)"
   } finally {
      Remove-Item $tmp -Force -ErrorAction SilentlyContinue
   }
   exit 0
}

# Desktop Phoenix: build the loader and injector, copy plugins to its home and
# restart Discord through the injector.
if (-not $Desktop) { throw "Use -Desktop to build or select a command such as -Test." }
Push-Location $RepoRoot
try {
   $profileName = if ($Release) { "release" } else { "dev-fast" }
   if (-not $SkipBuild) {
      # Git's MinGW dlltool writes raw-dylib import libraries its ld cannot
      # link, so take dlltool from the toolchain, with the `as` it runs from
      # its own directory, and keep Git's gcc for QuickJS and SQLite.
      $tools = Join-Path (Split-Path $TargetDir -Parent) "wintools"
      if (-not (Test-Path (Join-Path $tools "as.exe"))) {
         New-Item -ItemType Directory -Force $tools | Out-Null
         $sysroot = rustup run stable-x86_64-pc-windows-gnu rustc --print sysroot
         Copy-Item (Join-Path $sysroot "lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained\dlltool.exe") $tools -Force
         Copy-Item (Get-Command as.exe).Source $tools -Force
      }
      $env:PATH = "$tools;$env:PATH"
      $env:CARGO_TARGET_DIR = $TargetDir
      Write-Host "Building phoenix-loader and phoenix-inject (windows, profile=$profileName)..."
      $cargoArgs = @("+stable-x86_64-pc-windows-gnu", "build", "-p", "phoenix-loader", "-p", "phoenix-inject")
      if ($Release) { $cargoArgs += "--release" } else { $cargoArgs += @("--profile", "dev-fast") }
      & cargo @cargoArgs
      if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
   }

   $env:ESBUILD = Find-Esbuild
   node scripts/bundle-plugins.ts
   if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
   $pluginDir = Join-Path $env:LOCALAPPDATA "DiscordPhoenix\sunbird\plugins"
   New-Item -ItemType Directory -Force $pluginDir | Out-Null
   (Get-Content (Join-Path $RepoRoot "target\plugins\index.json") -Raw | ConvertFrom-Json) |
      ForEach-Object { Copy-Item (Join-Path $RepoRoot "target\plugins\$($_.name).js") $pluginDir -Force }

   if (-not $NoLaunch) {
      Get-Process Discord -ErrorAction SilentlyContinue |
         Where-Object { $_.Path -like "*DiscordPhoenix*" } |
         Stop-Process -Force
      Start-Sleep -Milliseconds 500
      $outDir = Join-Path $TargetDir $profileName
      $injectArgs = @()
      if ($NoRuntime) { $injectArgs += "--no-runtime" }
      $injectArgs += (Join-Path $outDir "phoenix.dll")
      & (Join-Path $outDir "phoenix-inject.exe") @injectArgs
      exit $LASTEXITCODE
   }
} finally {
   Pop-Location
}
exit 0
