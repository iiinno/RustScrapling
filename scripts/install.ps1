# Install RustScrapling from a GitHub Release (Windows x86_64) and optionally
# install Obscura (default browser) and Chrome for Testing (Cloudflare tier).
# Writes only under %LOCALAPPDATA%; no administrator rights are needed.
#
#   irm https://raw.githubusercontent.com/iiinno/RustScrapling/main/scripts/install.ps1 | iex
#
# Environment:
#   RUSTSCRAPLING_VERSION           release tag such as v0.1.1 (default: latest)
#   RUSTSCRAPLING_INSTALL_DIR       where rustscrapling.exe goes
#                                   (default: %LOCALAPPDATA%\rustscrapling\bin)
#   RUSTSCRAPLING_SKIP_BROWSER      set to 1 to skip Obscura installation
#   RUSTSCRAPLING_WITH_CHROME       set to 1 to also install Chrome for Testing
#   RUSTSCRAPLING_RELEASE_BASE_URL  replaces .../RustScrapling/releases (mirror, tests)
#
# The archive is checked against the release's SHA256SUMS, and the binary must
# run on this machine, before anything is put in place.

# A script block keeps variables out of the caller's session under `| iex`;
# failures are thrown, never `exit`, so that session is not closed.
& {
    $ErrorActionPreference = "Stop"
    $ProgressPreference = "SilentlyContinue"
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    if ($arch -ne "AMD64") {
        throw "install.ps1: no release binary is published for Windows $arch; build from source (see README.md)"
    }
    $target = "x86_64-pc-windows-msvc"

    $releases = if ($env:RUSTSCRAPLING_RELEASE_BASE_URL) { $env:RUSTSCRAPLING_RELEASE_BASE_URL.TrimEnd("/") } else { "https://github.com/iiinno/RustScrapling/releases" }
    if (-not $env:RUSTSCRAPLING_RELEASE_BASE_URL -and -not $releases.StartsWith("https://")) {
        throw "install.ps1: refusing a download without HTTPS"
    }
    $version = if ($env:RUSTSCRAPLING_VERSION) { $env:RUSTSCRAPLING_VERSION } else { "latest" }
    $sumsUrl = if ($version -eq "latest") { "$releases/latest/download/SHA256SUMS" } else { "$releases/download/$version/SHA256SUMS" }
    $skipBrowser = ($env:RUSTSCRAPLING_SKIP_BROWSER -match "^(1|true|yes)$")
    $withChrome = ($env:RUSTSCRAPLING_WITH_CHROME -match "^(1|true|yes)$")

    $work = Join-Path ([IO.Path]::GetTempPath()) ("rustscrapling-install-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $work | Out-Null
    try {
        $sums = Join-Path $work "SHA256SUMS"
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $sumsUrl -OutFile $sums
        } catch {
            throw "install.ps1: could not download $sumsUrl (check network connectivity or RUSTSCRAPLING_VERSION): $_"
        }
        $pattern = "^([0-9a-fA-F]{64}) [ *](rustscrapling-(v[0-9A-Za-z.+-]+)-$target\.zip)\s*$"
        $match = Get-Content -Path $sums | Select-String -Pattern $pattern | Select-Object -First 1
        if (-not $match) { throw "install.ps1: SHA256SUMS lists no archive for $target" }
        $expected = $match.Matches[0].Groups[1].Value
        $archive = $match.Matches[0].Groups[2].Value
        # Take the archive from the release the list names, even if "latest" moves.
        $tag = $match.Matches[0].Groups[3].Value
        if ($version -ne "latest" -and $tag -ne $version) {
            throw "install.ps1: release $version lists an archive of $tag"
        }

        Write-Host "Downloading $archive"
        $zip = Join-Path $work $archive
        Invoke-WebRequest -UseBasicParsing -Uri "$releases/download/$tag/$archive" -OutFile $zip
        $actual = (Get-FileHash -Algorithm SHA256 -Path $zip).Hash
        if ($actual -ne $expected) {
            throw "install.ps1: SHA-256 mismatch for ${archive}: expected $expected, got $actual; nothing was installed"
        }

        $unpacked = Join-Path $work "unpacked"
        Expand-Archive -Path $zip -DestinationPath $unpacked
        $exe = Join-Path $unpacked (Join-Path ($archive -replace "\.zip$", "") "rustscrapling.exe")
        if (-not (Test-Path -LiteralPath $exe)) { throw "install.ps1: $archive does not contain rustscrapling.exe" }
        $reported = & $exe --version
        if ($LASTEXITCODE -ne 0) {
            throw "install.ps1: the downloaded binary does not run here (exit $LASTEXITCODE; the Microsoft Visual C++ 2015-2022 x64 runtime may be missing); nothing was installed"
        }

        $directory = if ($env:RUSTSCRAPLING_INSTALL_DIR) { $env:RUSTSCRAPLING_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "rustscrapling\bin" }
        New-Item -ItemType Directory -Force -Path $directory | Out-Null
        $installed = Join-Path $directory "rustscrapling.exe"
        $aliasExe = Join-Path $directory "rscr.exe"
        Copy-Item -LiteralPath $exe -Destination $installed -Force
        Copy-Item -LiteralPath $exe -Destination $aliasExe -Force
        Write-Host "Installed $reported to $installed (short alias: $aliasExe)"

        if (-not $skipBrowser) {
            & $installed install obscura
            if ($LASTEXITCODE -ne 0) {
                throw "install.ps1: rustscrapling is installed, but Obscura is not; fix the error above and run: & `"$installed`" install obscura"
            }
        } else {
            Write-Host "Skipped Obscura installation (RUSTSCRAPLING_SKIP_BROWSER=1). Run 'rustscrapling install obscura' later to enable browser rendering."
        }

        if ($withChrome) {
            & $installed install chrome
            if ($LASTEXITCODE -ne 0) {
                throw "install.ps1: rustscrapling is installed, but Chrome for Testing is not; run: & `"$installed`" install chrome"
            }
        }

        if (($env:Path -split ";") -notcontains $directory) {
            Write-Host ""
            Write-Host "Add $directory to your PATH to run rustscrapling (or short alias rscr):"
            Write-Host "  [Environment]::SetEnvironmentVariable('Path', [Environment]::GetEnvironmentVariable('Path', 'User') + ';$directory', 'User')"
        }
        Write-Host ""
        Write-Host "Quick check:"
        Write-Host "  rustscrapling doctor   # or: rscr doctor"
        Write-Host "  rscr auto https://example.com --format md"
    } finally {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}
