$ErrorActionPreference = "Stop"

$Repo = "LEFTX1/antigravity-conversation-monitor"
$Branch = "main"
$ZipUrl = "https://github.com/$Repo/archive/refs/heads/$Branch.zip"
$PluginsRoot = Join-Path $env:USERPROFILE ".gemini\config\plugins"
$TargetDir = Join-Path $PluginsRoot "conversation-monitor"
$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("conversation-monitor-install-" + [Guid]::NewGuid().ToString("N"))

Write-Host "==> Installing Antigravity Conversation Monitor (对话状态监控)..." -ForegroundColor Cyan

try {
    New-Item -ItemType Directory -Force -Path $TempDir | Out-Null
    $ZipPath = Join-Path $TempDir "plugin.zip"

    Write-Host "    Downloading from $ZipUrl ..."
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -Uri $ZipUrl -OutFile $ZipPath -UseBasicParsing

    Expand-Archive -Path $ZipPath -DestinationPath $TempDir -Force
    $SourceRoot = Get-ChildItem -Path $TempDir -Directory | Select-Object -First 1 -ExpandProperty FullName
    if (-not $SourceRoot -or -not (Test-Path (Join-Path $SourceRoot "plugin.json"))) {
        throw "Downloaded archive does not contain plugin.json"
    }

    New-Item -ItemType Directory -Force -Path $TargetDir | Out-Null

    # Copy plugin manifests & docs while preserving existing local data/
    $Files = @("plugin.json", "README.md", "LICENSE", "mcp_config.json", "hooks.json")
    foreach ($f in $Files) {
        $srcFile = Join-Path $SourceRoot $f
        if (Test-Path $srcFile) {
            Copy-Item -Path $srcFile -Destination (Join-Path $TargetDir $f) -Force
        }
    }

    $Dirs = @("assets", "bin", "docs", "rust", "scripts", "skills", "ui")
    foreach ($d in $Dirs) {
        $srcSub = Join-Path $SourceRoot $d
        if (Test-Path $srcSub) {
            $dstSub = Join-Path $TargetDir $d
            if (Test-Path $dstSub) {
                Remove-Item -Path $dstSub -Recurse -Force
            }
            Copy-Item -Path $srcSub -Destination $dstSub -Recurse -Force
        }
    }

    Write-Host "    Installed plugin files to: $TargetDir" -ForegroundColor Green

    $BinPath = Join-Path $TargetDir "bin\conversation-monitor.exe"
    if (Get-Command cargo -ErrorAction SilentlyContinue) {
        Write-Host "    Building Rust binary via cargo build --release ..."
        Push-Location $TargetDir
        cargo build --release --manifest-path rust/Cargo.toml
        if ($LASTEXITCODE -eq 0 -and (Test-Path "rust\target\release\conversation-monitor.exe")) {
            New-Item -ItemType Directory -Force -Path "bin" | Out-Null
            if (Test-Path $BinPath) {
                $OldBin = "$BinPath.old"
                Remove-Item -Path $OldBin -Force -ErrorAction SilentlyContinue
                try { Move-Item -Path $BinPath -Destination $OldBin -Force } catch {}
            }
            Copy-Item "rust\target\release\conversation-monitor.exe" $BinPath -Force
        }
        Pop-Location
    }
    if (Test-Path $BinPath) {
        Write-Host "    Native Rust binary ready (zero Python dependency)." -ForegroundColor Green
    } else {
        Write-Warning "Native binary not found at $BinPath and cargo is not installed."
    }

    Write-Host ""
    Write-Host "Done! Next steps / 下一步：" -ForegroundColor Cyan
    Write-Host "  1. Restart Antigravity (or toggle the plugin in Customizations > Installed)."
    Write-Host "  2. Ask Antigravity: '打开对话状态监控面板' or open '对话状态监控' from the sidebar."
    Write-Host "  3. Existing local state (if any) was preserved."
}
finally {
    if (Test-Path $TempDir) {
        Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
