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
    $Files = @("plugin.json", "README.md", "CHANGELOG.md", "LICENSE", "requirements.txt", "pyproject.toml", "mcp_config.json", "hooks.json")
    foreach ($f in $Files) {
        $srcFile = Join-Path $SourceRoot $f
        if (Test-Path $srcFile) {
            Copy-Item -Path $srcFile -Destination (Join-Path $TargetDir $f) -Force
        }
    }

    $Dirs = @("assets", "scripts", "skills", "ui")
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

    $Refreshed = $false
    try {
        $LsAddr = $env:ANTIGRAVITY_LS_ADDRESS
        $LsCsrf = $env:ANTIGRAVITY_CSRF_TOKEN
        if (-not $LsAddr -or -not $LsCsrf) {
            foreach ($sub in @("antigravity", "antigravity-ide")) {
                $dDir = Join-Path $env:USERPROFILE ".gemini\$sub\daemon"
                if (Test-Path $dDir) {
                    $latest = Get-ChildItem $dDir -Filter "*.json" -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
                    if ($latest) {
                        $dInfo = Get-Content $latest.FullName -Raw | ConvertFrom-Json
                        if ($dInfo.httpPort -and $dInfo.csrfToken -and (Get-Process -Id ([int]$dInfo.pid) -ErrorAction SilentlyContinue)) {
                            $LsAddr = "127.0.0.1:$($dInfo.httpPort)"
                            $LsCsrf = "$($dInfo.csrfToken)"
                            break
                        }
                    }
                }
            }
        }
        if ($LsAddr -and $LsCsrf) {
            $LsAddr = $LsAddr -replace '^localhost:', '127.0.0.1:'
            Invoke-RestMethod -Uri "http://$LsAddr/exa.language_server_pb.LanguageServerService/RefreshMcpServers" -Method Post -Headers @{ "Content-Type" = "application/json"; "x-codeium-csrf-token" = $LsCsrf } -Body '{"serverName":"conversation-monitor_status"}' -TimeoutSec 3 | Out-Null
            $Refreshed = $true
            Write-Host "    Triggered Antigravity MCP hot-reload (conversation-monitor_status)." -ForegroundColor Green
        }
    } catch {}

    $PyCmd = Get-Command python -ErrorAction SilentlyContinue
    if (-not $PyCmd) {
        $PyCmd = Get-Command python3 -ErrorAction SilentlyContinue
    }

    if ($PyCmd) {
        & $PyCmd.Source -c "import mcp" 2>$null
        if ($LASTEXITCODE -ne 0) {
            Write-Host "    Installing Python dependency: mcp ..."
            $ReqPath = Join-Path $TargetDir "requirements.txt"
            if (Test-Path $ReqPath) {
                & $PyCmd.Source -m pip install -q -r $ReqPath
            } else {
                & $PyCmd.Source -m pip install -q "mcp>=1.2.0"
            }
            if ($LASTEXITCODE -ne 0) {
                Write-Warning "Failed to auto-install 'mcp'. Please run: python -m pip install mcp"
            } else {
                Write-Host "    Python dependency 'mcp' is ready." -ForegroundColor Green
            }
        } else {
            Write-Host "    Python dependency 'mcp' already installed." -ForegroundColor Green
        }
    } else {
        Write-Warning "Python was not found in PATH. Please install Python 3.10+ and run: pip install mcp"
    }

    Write-Host ""
    Write-Host "Done! Next steps / 下一步：" -ForegroundColor Cyan
    if ($Refreshed) {
        Write-Host "  1. MCP server reloaded automatically; reopen '对话状态监控' panel if it is currently open."
    } else {
        Write-Host "  1. Restart Antigravity (or toggle the plugin in Customizations > Installed)."
    }
    Write-Host "  2. Ask Antigravity: '打开对话状态监控面板' or open '对话状态监控' from the sidebar."
    Write-Host "  3. Existing local state (if any) was preserved."
}
finally {
    if (Test-Path $TempDir) {
        Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
