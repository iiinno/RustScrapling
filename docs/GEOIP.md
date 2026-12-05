# Offline GeoIP & Geo-Locale Fingerprint Alignment

RustScrapling aligns `timezone`, `locale`, and `Accept-Language` across the HTTP tier (`rustscrapling-http` / `rustscrapling-fetch`), the CDP browser tier (`rustscrapling-browser`), and CLI JSON output (`rustscrapling-cli`) without ever making external IP-lookup HTTP requests.

## Resolution Policy

1. **Direct connections (no proxy or `--direct`)**:
   - Derives `timezone` from `TZ`, `/etc/timezone`, or `/etc/localtime` (`zoneinfo/...`).
   - Derives `locale` from `LC_ALL`, `LC_MESSAGES`, or `LANG` (ignoring `C` / `POSIX`), normalizing to BCP 47 (e.g. `ja_JP.UTF-8` -> `ja-JP`).
   - Synthesizes a matching `Accept-Language` header (e.g. `ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7` or `en-US,en;q=0.9`).
2. **Proxied connections (`--proxy`)**:
   - Extracts the proxy host (stripping any embedded credentials) and performs a **strictly offline** CIDR lookup (`OfflineGeoIp::lookup_proxy`).
   - Never queries external IP-lookup APIs (no `ipinfo.io`, `ip-api.com`, `ifconfig.me`, etc.).
   - If the proxy IP matches a local database or built-in CIDR range, derives the country's canonical `timezone`, `locale`, `Accept-Language`, and `egress_country`.
   - If the proxy host is a hostname or an unmapped/private IP, falls back to neutral `UTC` / `en-US` with `egress_country: null` so the host's real local timezone is never leaked over a proxy.
3. **Explicit user overrides (highest precedence)**:
   - CLI flags `--timezone`, `--locale`, `--accept-language`, and explicit `Accept-Language` request headers always win over both OS and GeoIP derivation.
   - Setting `--locale` without `--accept-language` automatically updates `Accept-Language` to match the overridden locale.

## Browser & HTTP Alignment

- **HTTP tier**: sends the resolved `Accept-Language` header unless the request already carries an explicit `Accept-Language` header (case-insensitive).
- **Browser tier (CDP)**:
  - `Emulation.setTimezoneOverride` aligns `Intl.DateTimeFormat().resolvedOptions().timeZone` and `Date` offsets.
  - `Emulation.setLocaleOverride` aligns `Intl.*` locale resolution.
  - `Emulation.setUserAgentOverride` receives `acceptLanguage`, aligning the browser's HTTP `Accept-Language` header, `navigator.language`, and `navigator.languages` (including out-of-process iframes).
- **CLI / Fetch JSON metadata**: includes `"fingerprint": { "timezone": "...", "locale": "...", "egress_country": "..." }`.

## Offline GeoIP Data Format & Configuration

Point RustScrapling to a local CSV/TSV CIDR database via either:

- CLI flag: `--geoip-db /path/to/geoip.csv`
- Environment variable: `RUSTSCRAPLING_GEOIP_DB=/path/to/geoip.csv`

### File Format

Plain UTF-8 CSV (or TSV) with `#` comments and an optional header row:

```csv
# cidr,country_code,timezone,locale
cidr,country_code,timezone,locale
203.0.113.0/24,JP,Asia/Tokyo,ja-JP
198.51.100.0/24,DE,Europe/Berlin,de-DE
2001:db8:abcd::/48,GB,Europe/London,en-GB
```

- `timezone` and `locale` columns are optional; when omitted, RustScrapling maps `country_code` (ISO 3166-1 alpha-2) to its built-in defaults.
- Custom database entries are evaluated **before** the built-in table using **longest-prefix match**.

## Data Sources & Licenses

### Built-in Lightweight Table
- **Source**: Public Regional Internet Registry (RIR) delegation summaries (APNIC, ARIN, RIPE NCC, LACNIC) covering major IPv4 and IPv6 blocks.
- **License**: Public factual allocation records; no proprietary third-party database is bundled in this repository.
- **Scope**: Intended as a zero-dependency baseline for common regions. For production proxy pools with broad global coverage, supply an external offline CSV via `--geoip-db` or `RUSTSCRAPLING_GEOIP_DB`.

### Recommended External Offline Databases (Not Bundled)

| Provider | Dataset | License | Notes |
| --- | --- | --- | --- |
| **RIR Delegated Extended Stats** | `delegated-*-extended-latest` (APNIC/ARIN/RIPE/LACNIC/AFRINIC) | Public allocation data | Free, no account required; convert ranges to CIDR + ISO-3166 country code. |
| **DB-IP** | IP to Country Lite (CSV) | [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/) | Attribution required when redistributing; convert start/end IP ranges to CIDR rows. |
| **MaxMind** | GeoLite2 Country (CSV) | GeoLite2 EULA / CC BY-SA 4.0 | Requires a free MaxMind account & license key; do **not** commit database files or license keys into Git. |

## Update Procedure

1. **Download updated data offline** (e.g., monthly RIR delegated files or DB-IP Country Lite CSV) to a local directory outside the Git repository (such as `/var/lib/rustscrapling/geoip.csv` or `~/.local/share/rustscrapling/geoip.csv`).
2. **Convert to RustScrapling CSV format** (`cidr,country_code[,timezone[,locale]]`) if the upstream source uses start/end IP ranges.
3. **Validate the file locally** with zero external traffic:
   ```bash
   RUSTSCRAPLING_GEOIP_DB=/path/to/geoip.csv \
     rustscrapling get --proxy http://198.51.100.10:8080 https://example.com
   ```
   Or run the offline unit test suite:
   ```bash
   cargo test -p rustscrapling-fetch --test fingerprint_geo_locale --locked
   ```
4. **If updating the built-in CIDR table** in `crates/rustscrapling-fetch/src/fingerprint.rs`:
   - Only add prefixes derived from public RIR delegation records (never copy proprietary GeoIP databases into source control).
   - Run `cargo test -p rustscrapling-fetch --test fingerprint_geo_locale --locked` to verify longest-prefix matching and zero regressions.
   - Record any third-party attribution in `NOTICE` if a CC-BY dataset is ever redistributed.
