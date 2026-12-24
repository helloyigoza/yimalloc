# yimalloc Windows benchmark driver (dependency-free harness, harness = false).
#
#   powershell -File benches/run_all.ps1
#   powershell -File benches/run_all.ps1 -Full
#   powershell -File benches/run_all.ps1 -RssCompare
param(
    [switch]$Full,
    [switch]$RssCompare,
    [string]$Features = ""
)

$ErrorActionPreference = "Continue"
Set-Location (Join-Path $PSScriptRoot "..")

$benches = @(
    "alloc_churn", "micro", "multithread", "procon", "mixed",
    "large", "realloc", "latency", "rss", "replay"
)
$tag = if ($Full) { "full" } else { "fast" }
if ($Features) { $tag = "$tag-$Features" }
$stamp = [DateTime]::UtcNow.ToString("yyyyMMddTHHmmssZ")
$out = Join-Path "target/bench-results" "${stamp}_$tag"
New-Item -ItemType Directory -Force -Path $out | Out-Null

if ($Full) {
    Remove-Item Env:YIMALLOC_BENCH_OPS -ErrorAction SilentlyContinue
    Remove-Item Env:YIMALLOC_MICRO_ITERS -ErrorAction SilentlyContinue
} else {
    if (-not $env:YIMALLOC_BENCH_OPS) { $env:YIMALLOC_BENCH_OPS = "20000" }
    if (-not $env:YIMALLOC_MICRO_ITERS) { $env:YIMALLOC_MICRO_ITERS = "20000" }
}

$featureArgs = @()
if ($Features) { $featureArgs = @("--features", $Features) }

$allLog = Join-Path $out "all.log"
$header = "# yimalloc bench run $([DateTime]::UtcNow.ToString('o')) mode=$tag features=$(if ($Features) { $Features } else { 'default' }) out=$out"
$header | Tee-Object -FilePath $allLog
"# rustc=$(rustc --version) os=$([System.Environment]::OSVersion.VersionString)" | Tee-Object -FilePath $allLog -Append

foreach ($bench in $benches) {
    "=== running $bench ===" | Tee-Object -FilePath $allLog -Append
    $log = Join-Path $out "$bench.log"
    cmd /c "cargo bench --bench $bench $($featureArgs -join ' ') > `"$log`" 2>&1"
    if ($LASTEXITCODE -ne 0) { throw "cargo bench --bench $bench failed: $LASTEXITCODE" }
    Get-Content $log | Tee-Object -FilePath $allLog -Append
}

if ($RssCompare) {
    "=== running rss (system baseline) ===" | Tee-Object -FilePath $allLog -Append
    $env:YIMALLOC_RSS_IMPL = "system"
    $log = Join-Path $out "rss_system.log"
    cmd /c "cargo bench --bench rss $($featureArgs -join ' ') > `"$log`" 2>&1"
    Remove-Item Env:YIMALLOC_RSS_IMPL -ErrorAction SilentlyContinue
    if ($LASTEXITCODE -ne 0) { throw "system rss bench failed: $LASTEXITCODE" }
    Get-Content $log | Tee-Object -FilePath $allLog -Append
}

$summary = Join-Path $out "summary.txt"
$lines = Get-ChildItem $out -Filter *.log | Where-Object { $_.Name -ne "all.log" } | ForEach-Object {
    Select-String -Path $_.FullName -Pattern '^BENCH\|' | ForEach-Object { $_.Line }
}
@(
    "# consolidated $([DateTime]::UtcNow.ToString('o')) mode=$tag"
    "# Legend: BENCH|suite|alloc|... parse these lines for results/*.md"
    $lines
) | Set-Content -Path $summary -Encoding utf8
Get-Content $summary
Write-Output "# full logs: $out"
Write-Output $out
