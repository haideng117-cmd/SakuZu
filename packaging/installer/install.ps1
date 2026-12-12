<#
.SYNOPSIS
  SakuZu Windows Downloader & Installer
.DESCRIPTION
  Downloads the latest SakuZu release from GitHub (haideng117-cmd/SakuZu),
  extracts the app, CLI, and bundled Python tools to %LOCALAPPDATA%\SakuZu,
  creates a Desktop shortcut, and checks Python dependencies.
#>
param(
  [string]$InstallDir = "$env:LOCALAPPDATA\SakuZu",
  [string]$Repo = "haideng117-cmd/SakuZu",
  [string]$Tag = "latest"
)

$ErrorActionPreference = "Stop"
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

Write-Host "========================================" -ForegroundColor Cyan
Write-Host "  SakuZu セットアップ / アップデータ" -ForegroundColor Cyan
Write-Host "========================================" -ForegroundColor Cyan

# 1. Fetch release metadata
$apiUrl = if ($Tag -eq "latest") {
  "https://api.github.com/repos/$Repo/releases/latest"
} else {
  "https://api.github.com/repos/$Repo/releases/tags/$Tag"
}

Write-Host "[1/4] 最新リリース情報を取得中 ($Repo)..."
$headers = @{ "User-Agent" = "SakuZu-Installer" }
try {
  $release = Invoke-RestMethod -Uri $apiUrl -Headers $headers
} catch {
  Write-Error "リリース情報の取得に失敗しました。リポジトリが公開されているか、ネットワーク接続を確認してください。`n詳細: $_"
  exit 1
}

$asset = $release.assets | Where-Object { $_.name -match "(SakuZu|cadcraft-jww)-windows-x86_64\.zip$" } | Select-Object -First 1
if (-not $asset) {
  Write-Error "Windows 用 ZIP アセットが見つかりませんでした (Release: $($release.tag_name))。"
  exit 1
}

Write-Host "  -> 対象バージョン: $($release.tag_name) ($($asset.name))" -ForegroundColor Green

# 2. Download archive
$tmpZip = Join-Path $env:TEMP $asset.name
Write-Host "[2/4] ダウンロード中..."
Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $tmpZip -Headers $headers -UseBasicParsing

# 3. Extract to InstallDir
Write-Host "[3/4] 展開先へ配置中 ($InstallDir)..."
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
Expand-Archive -Path $tmpZip -DestinationPath $InstallDir -Force
Remove-Item -Path $tmpZip -Force -ErrorAction SilentlyContinue

# Ensure live control port env var
if (-not [Environment]::GetEnvironmentVariable("CADCRAFT_CONTROL_PORT", "User")) {
  [Environment]::SetEnvironmentVariable("CADCRAFT_CONTROL_PORT", "7979", "User")
  Write-Host "  -> 環境変数 CADCRAFT_CONTROL_PORT=7979 を設定しました" -ForegroundColor DarkCyan
}

# Create Desktop shortcut
$exePath = Join-Path $InstallDir "sakuzu.exe"
if (-not (Test-Path $exePath)) { $exePath = Join-Path $InstallDir "cadcraft.exe" }
if (Test-Path $exePath) {
  $desktop = [Environment]::GetFolderPath("Desktop")
  $lnkPath = Join-Path $desktop "SakuZu.lnk"
  $shell = New-Object -ComObject WScript.Shell
  $shortcut = $shell.CreateShortcut($lnkPath)
  $shortcut.TargetPath = $exePath
  $shortcut.WorkingDirectory = $InstallDir
  $shortcut.Description = "SakuZu (JWW対応・AI連携CAD)"
  $shortcut.Save()
  Write-Host "  -> デスクトップにショートカットを作成しました: $lnkPath" -ForegroundColor Green
}

# 4. Check Python dependencies for bundled tools/
Write-Host "[4/4] 同梱 Python ツール (tools/) の環境チェック..."
$py = Get-Command python -ErrorAction SilentlyContinue
if ($py) {
  & python -c "import ezdxf, pymupdf" 2>$null
  if ($LASTEXITCODE -ne 0) {
    Write-Host "  -> 補助ツール用ライブラリ (ezdxf, pymupdf) をインストール中..." -ForegroundColor Yellow
    & python -m pip install --user --quiet ezdxf pymupdf
  } else {
    Write-Host "  -> Python 依存ライブラリ OK (ezdxf, pymupdf)" -ForegroundColor Green
  }
} else {
  Write-Host "  -> Python が未検出です（本体 CAD はそのまま使えます。補助ツール利用時は Python 3.10+ を導入してください）" -ForegroundColor Yellow
}

Write-Host ""
Write-Host "セットアップ完了！" -ForegroundColor Green
Write-Host "  本体フォルダ : $InstallDir"
Write-Host "  CLI パス     : $(Join-Path $InstallDir 'cadcraft-cli.exe')"
Write-Host "  補助ツール   : $(Join-Path $InstallDir 'tools')"
