<#
    Сборка программы целиком.

    Что делает:
    1. Собирает агента и фоновые части (общие крейты).
    2. Собирает окно настроек вместе с интерфейсом.
    3. Кладёт окно рядом с агентом: агент ищет его именно там.
    4. Подписывает файлы, если указан сертификат.

    Почему окно собирается через Tauri, а не через cargo: Tauri при сборке
    встраивает интерфейс в программу. Обычная сборка через cargo оставляет
    адрес сервера разработки — и окно показывает страницу «localhost
    отказано в подключении».

    Подпись (необязательно):
      -PfxPath       путь к .pfx с закрытым ключом
      -PfxPassword   пароль от .pfx
      -CertThumbprint  отпечаток сертификата из хранилища (вместо .pfx)
      -TimestampUrl  сервер метки времени

    Пример:
      powershell -ExecutionPolicy Bypass -File build.ps1 `
          -PfxPath C:\keys\kvant.pfx -PfxPassword secret

    Node.js может быть установлен отдельным каталогом и не попадать в PATH.
    Тогда путь к npx указывается явно:
      powershell -ExecutionPolicy Bypass -File build.ps1 `
          -NpxPath C:\tools\node\npx.cmd

    Без сертификата сборка проходит как обычно, но SmartScreen будет
    предупреждать о неизвестном издателе.

    Запуск: powershell -ExecutionPolicy Bypass -File build.ps1
#>

param(
    [string]$PfxPath = "",
    [string]$PfxPassword = "",
    [string]$CertThumbprint = "",
    [string]$TimestampUrl = "http://timestamp.digicert.com",
    [string]$NpxPath = ""
)

# Строгий режим мешает: cargo и npm пишут обычные сообщения о ходе
# сборки в stderr, и PowerShell считает их ошибками. Поэтому код
# возврата проверяется вручную.
$ErrorActionPreference = "Continue"

$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$uiRoot = "$root\apps\kv-ui"

# В собранных файлах не должно оставаться личных путей: паника печатает
# путь к исходнику, а профиль пользователя виден в путях к зависимостям.
# Кодированная переменная нужна потому, что путь проекта содержит пробелы.
$separator = [char]0x1f
$remapRoots = @($root)
$rootAlias = $root.Replace('Kvidia App', 'KVIDIA App')
if ($rootAlias -cne $root) { $remapRoots += $rootAlias }
$env:CARGO_ENCODED_RUSTFLAGS = @(
    ($remapRoots | ForEach-Object { "--remap-path-prefix=$_=kvant" })
    "--remap-path-prefix=$env:USERPROFILE=user"
) -join $separator

# Cargo не всегда прописан в PATH, а запускать скрипт удобно откуда угодно.
$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if (Test-Path $cargoBin) {
    $env:PATH = "$cargoBin;$env:PATH"
}

function Invoke-Step {
    param([string]$Title, [scriptblock]$Action)

    Write-Host $Title
    & $Action
    if ($LASTEXITCODE -ne 0) {
        throw "$Title не удалось"
    }
}

Invoke-Step "Собираем агента…" {
    cargo build --release --locked --manifest-path "$root\Cargo.toml"
}

# Cargo собирает библиотеку как kv_hook.dll. Агент ищет её под именем
# kv-hook.dll: так она называется в установщике и рядом с агентом.
Invoke-Step "Готовим DLL-захват…" {
    $hookBuilt = "$root\target\release\kv_hook.dll"
    $hookTarget = "$root\target\release\kv-hook.dll"
    if (-not (Test-Path $hookBuilt)) {
        throw "не собралась kv_hook.dll: $hookBuilt"
    }
    Copy-Item $hookBuilt $hookTarget -Force
    Write-Host "DLL-захват: $hookTarget"
}

Invoke-Step "Собираем окно настроек…" {
    # npx может быть не в PATH: Node ставят через nvm, fnm или отдельным
    # каталогом. Ищем рядом с node и в обычных местах установки, а если не
    # нашли — честно останавливаемся: иначе рядом остался бы старый kv-ui.exe.
    $npx = $NpxPath
    if (-not $npx) {
        $command = Get-Command npx -ErrorAction SilentlyContinue
        if ($command) { $npx = $command.Source }
    }
    if (-not $npx) {
        $node = Get-Command node -ErrorAction SilentlyContinue
        if ($node) {
            $candidate = Join-Path (Split-Path $node.Source -Parent) "npx.cmd"
            if (Test-Path $candidate) { $npx = $candidate }
        }
    }
    if (-not $npx) {
        foreach ($dir in @(
            "$env:ProgramFiles\nodejs",
            "${env:ProgramFiles(x86)}\nodejs",
            "$env:LOCALAPPDATA\Programs\nodejs"
        )) {
            $candidate = Join-Path $dir "npx.cmd"
            if (Test-Path $candidate) { $npx = $candidate; break }
        }
    }
    if (-not $npx) {
        throw "npx не найден: установите Node.js 20+ или укажите -NpxPath"
    }
    if (-not (Test-Path $npx)) {
        throw "npx не найден по указанному пути: $npx"
    }
    # npx.cmd запускает node.exe из своего каталога, но ищет его в PATH.
    # Если Node лежит рядом с npx и не добавлен в PATH, добавляем на время
    # сборки — иначе npx завершится с «node не является командой».
    $env:PATH = "$(Split-Path $npx -Parent);$env:PATH"

    Push-Location $uiRoot
    try {
        $npm = Join-Path (Split-Path $npx -Parent) "npm.cmd"
    if (-not (Test-Path $npm)) {
        throw "npm.cmd не найден рядом с npx: $npm"
    }
    & $npm ci
    if ($LASTEXITCODE -ne 0) {
        throw "npm ci завершился с кодом $LASTEXITCODE"
    }
    & $npx tauri build --no-bundle
        if ($LASTEXITCODE -ne 0) {
            throw "сборка окна настроек завершилась с кодом $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

Invoke-Step "Собираем установщик…" {
    # custom-protocol выключает dev-режим Tauri и абсолютный config_parent в бинарнике.
    cargo build --release --locked --manifest-path "$root\apps\kv-setup\src-tauri\Cargo.toml" --features tauri/custom-protocol
}

# --- Подпись ---------------------------------------------------------------
#
# SmartScreen пускает неподписанный файл только после подтверждения. Подпись
# снимает это предупреждение, но требует сертификата: без него шаг просто
# пропускается, и сборка остаётся рабочей.

function Find-SignTool {
    $roots = @(
        "${env:ProgramFiles(x86)}\Windows Kits\10\bin",
        "$env:ProgramFiles\Windows Kits\10\bin"
    )
    foreach ($root in $roots) {
        if (-not (Test-Path $root)) { continue }
        $tool = Get-ChildItem $root -Recurse -Filter signtool.exe -ErrorAction SilentlyContinue |
            Where-Object { $_.DirectoryName -match '\\x64$' } |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($tool) { return $tool.FullName }
    }
    return $null
}

function Sign-File {
    param([string]$Path)

    $arguments = @("sign", "/fd", "SHA256", "/tr", $TimestampUrl, "/td", "SHA256")
    if ($PfxPath) {
        $arguments += @("/f", $PfxPath, "/p", $PfxPassword)
    } else {
        # Сертификат из хранилища: пароль не нужен и не попадает в аргументы.
        $arguments += @("/sha1", $CertThumbprint)
    }
    $arguments += $Path

    & $SignTool @arguments
    if ($LASTEXITCODE -ne 0) {
        throw "не удалось подписать $Path"
    }
    Write-Host "Подписано: $Path"
}

# Агент ищет окно рядом с собой — иначе он не сможет его открыть.
$built = "$uiRoot\src-tauri\target\release\kv-ui.exe"
$target = "$root\target\release\kv-ui.exe"
if (-not (Test-Path $built)) {
    throw "окно настроек не найдено по пути $built"
}
try {
    Copy-Item $built $target -Force
    Write-Host "Окно настроек: $target"
} catch {
    throw "не удалось обновить окно настроек: закройте его и соберите снова. $($_.Exception.Message)"
}

# CRU: пользовательские разрешения и EDID. Кладём отдельной папкой рядом
# с программой; исходники и лицензия — в cru-1.5.3.
$cruSource = "$root\cru-1.5.3"
$cruTarget = "$root\target\release\cru"
if (Test-Path "$cruSource\CRU.exe") {
    New-Item -ItemType Directory -Force $cruTarget | Out-Null
    foreach ($name in @("CRU.exe", "reset-all.exe", "restart64.exe", "Info.txt")) {
        $source = Join-Path $cruSource $name
        if (Test-Path $source) {
            Copy-Item $source (Join-Path $cruTarget $name) -Force
        }
    }
    Write-Host "CRU: $cruTarget"
} else {
    Write-Warning "CRU не найден в $cruSource — кнопки CRU не заработают."
}

# --- Установщик ------------------------------------------------------------
#
# KvantSetup.exe = собранное окно установщика + хвост с файлами программы.
# Хвост формата [длина манифеста u32][манифест][файлы][длина u64][KVPAY001].
# Установщик читает собственный файл, распаковывает содержимое и кладёт копию
# себя без хвоста как uninstall.exe.

function New-KvantSetup {
    # Ошибки копирования и записи должны останавливать сборку, а не
    # оставлять на диске полусобранный установщик.
    $ErrorActionPreference = "Stop"

    if (Get-Process KvantSetup -ErrorAction SilentlyContinue) {
        throw "закройте KvantSetup.exe и соберите установщик снова"
    }

    $setupSource = "$root\apps\kv-setup\src-tauri\target\release\kv-setup.exe"
    if (-not (Test-Path $setupSource)) {
        throw "установщик не собран: $setupSource"
    }

    $entries = @(
        @{ Name = "kv-agent.exe"; Path = "$root\target\release\kv-agent.exe" },
        @{ Name = "kv-hook.dll"; Path = "$root\target\release\kv-hook.dll" },
        @{ Name = "kv-ui.exe"; Path = $target },
        @{ Name = "cru/CRU.exe"; Path = "$root\target\release\cru\CRU.exe" },
        @{ Name = "cru/reset-all.exe"; Path = "$root\target\release\cru\reset-all.exe" },
        @{ Name = "cru/restart64.exe"; Path = "$root\target\release\cru\restart64.exe" },
        @{ Name = "cru/Info.txt"; Path = "$root\target\release\cru\Info.txt" },
        @{ Name = "LICENSE"; Path = "$root\LICENSE" },
        @{ Name = "THIRD_PARTY_NOTICES.txt"; Path = "$root\THIRD_PARTY_NOTICES.txt" },
        @{ Name = "NOTICE-NVIDIA-Profile-Inspector.txt"; Path = "$root\crates\kv-nvapi\data\NOTICE.md" }
    )
    foreach ($entry in $entries) {
        if (-not (Test-Path $entry.Path)) {
            throw "для установщика не найден $($entry.Path)"
        }
    }

    $setupTarget = "$root\target\release\KvantSetup.exe"
    Copy-Item $setupSource $setupTarget -Force

    $lines = foreach ($entry in $entries) {
        $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $entry.Path).Hash.ToLowerInvariant()
        "$($entry.Name)|$((Get-Item $entry.Path).Length)|$hash"
    }
    $manifest = (New-Object System.Text.UTF8Encoding($false)).GetBytes(($lines -join "`n"))
    $payloadLength = 4 + $manifest.Length
    foreach ($entry in $entries) {
        $payloadLength += (Get-Item $entry.Path).Length
    }

    $stream = [IO.File]::Open($setupTarget, [IO.FileMode]::Append, [IO.FileAccess]::Write)
    $writer = New-Object IO.BinaryWriter($stream)
    try {
        $writer.Write([uint32]$manifest.Length)
        $writer.Write($manifest)
        foreach ($entry in $entries) {
            $writer.Write([IO.File]::ReadAllBytes($entry.Path))
        }
        $writer.Write([uint64]$payloadLength)
        $writer.Write([Text.Encoding]::ASCII.GetBytes("KVPAY001"))
        $writer.Flush()
    } finally {
        $writer.Close()
    }

    Write-Host "Установщик: $setupTarget"
}

Invoke-Step "Упаковываем установщик…" {
    New-KvantSetup
}

function Assert-NoBuildPaths {
    param([string[]]$Paths)

    $needles = @($root, $rootAlias, $env:USERPROFILE, $env:USERNAME) |
        Where-Object { $_ } |
        Select-Object -Unique
    foreach ($path in $Paths) {
        $bytes = [IO.File]::ReadAllBytes($path)
        $utf8 = [Text.Encoding]::UTF8.GetString($bytes)
        $utf16 = [Text.Encoding]::Unicode.GetString($bytes)
        foreach ($needle in $needles) {
            if ($utf8.Contains($needle) -or $utf16.Contains($needle)) {
                throw "в $path остался личный путь: $needle"
            }
        }
    }
}

Invoke-Step "Проверяем артефакты на личные пути…" {
    Assert-NoBuildPaths @(
        "$root\target\release\kv-agent.exe",
        "$root\target\release\kv-hook.dll",
        $target,
        "$root\apps\kv-setup\src-tauri\target\release\kv-setup.exe",
        "$root\target\release\KvantSetup.exe"
    )
}

$files = @(
    "$root\target\release\kv-agent.exe",
    "$root\target\release\kv-hook.dll",
    "$root\target\release\KvantSetup.exe"
)
if (Test-Path $target) { $files += $target }

if ($PfxPath -or $CertThumbprint) {
    $SignTool = Find-SignTool
    if (-not $SignTool) {
        throw "signtool.exe не найден: установите Windows SDK (Windows Kits\10\bin)"
    }
    Invoke-Step "Подписываем файлы…" {
        foreach ($file in $files) {
            Sign-File $file
        }
        foreach ($file in $files) {
            & $SignTool verify /pa /q $file
            if ($LASTEXITCODE -ne 0) {
                throw "проверка подписи не прошла: $file"
            }
        }
        Write-Host "Подписи проверены."
    }
} else {
    Write-Host ""
    Write-Host "Подпись не выполнена: сертификат не указан."
    Write-Host "SmartScreen будет предупреждать о неизвестном издателе, пока файлы не подписаны."
    Write-Host "Передайте -PfxPath и -PfxPassword или -CertThumbprint, чтобы подписать."
}

# Установщик кладём и в корень проекта: оттуда его удобно запускать, не
# разыскивая в target\release. Копия делается после подписи, чтобы файл
# в корне был ровно тем же, что и собранный.
$rootInstaller = Join-Path $root "KvantSetup.exe"
try {
    Copy-Item "$root\target\release\KvantSetup.exe" $rootInstaller -Force
    Write-Host "Установщик в корне: $rootInstaller"
} catch {
    Write-Warning "Не удалось обновить установщик в корне проекта."
    Write-Warning $_.Exception.Message
}

Write-Host ""
Write-Host "Готово. Программа:"
Write-Host "  $root\target\release\kv-agent.exe  — фоновый агент"
Write-Host "  $root\target\release\kv-ui.exe     — окно настроек"
Write-Host "  $root\target\release\KvantSetup.exe — установщик"
Write-Host "  $rootInstaller — установщик в корне проекта"
Write-Host ""
Write-Host "Запуск: откройте kv-ui.exe или установите программу через KvantSetup.exe."
