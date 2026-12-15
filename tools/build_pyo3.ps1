# 构建 openfic-chunking PyO3 扩展并复制到 bridge/_pyo3（abi3 基线 CPython 3.9+）。
# 用法（在仓库根执行）： pwsh -File tools/build_pyo3.ps1
$ErrorActionPreference = 'Stop'
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
$repo = Split-Path -Parent $PSScriptRoot
Set-Location -LiteralPath $repo
Write-Output '构建 openfic-pyo3 (release)...'
cargo build --release -p openfic-pyo3
if ($LASTEXITCODE -ne 0) { throw "cargo build failed: $LASTEXITCODE" }
$srcDir = Join-Path $repo 'target\release'
$dstDir = Join-Path $repo 'bridge\_pyo3'
New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
$src = Get-ChildItem -LiteralPath $srcDir -Filter 'openfic_chunking_pyo3*.pyd' | Select-Object -First 1
if (-not $src) {
  # Windows cargo 产物是 .dll；Python 只能 import .pyd，复制时改后缀
  $src = Get-ChildItem -LiteralPath $srcDir -Filter 'openfic_chunking_pyo3.dll' | Select-Object -First 1
  if (-not $src) { throw "未找到 openfic_chunking_pyo3.dll/.pyd（已检查 $srcDir）" }
  $dest = Join-Path $dstDir 'openfic_chunking_pyo3.pyd'
} else {
  $dest = Join-Path $dstDir $src.Name
}
Copy-Item -LiteralPath $src.FullName -Destination $dest -Force
Write-Output "已复制到 $dest"
python -c "import sys; sys.path.insert(0, 'bridge/_pyo3'); import openfic_chunking_pyo3 as m; print('pyo3 import OK:', m.chunk_split('段落A\n\n段落B', 10, 0))"
