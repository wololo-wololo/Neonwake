[CmdletBinding()]
param(
    [string]$QtPrefix,
    [switch]$WithoutLauncher,
    [switch]$CheckOnly,
    [string]$BuildDirectory = '_Build/neonwake-windows',
    [ValidateRange(1, 128)][int]$Jobs = 4
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$repoRoot = Split-Path -Parent $PSScriptRoot

function Invoke-Checked {
    param([string]$Program, [string[]]$Arguments)
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Program failed with exit code $LASTEXITCODE"
    }
}

Push-Location $repoRoot
try {
    $missing = @()
    foreach ($tool in @('git', 'cmake', 'ctest', 'ninja', 'python', 'clang-cl')) {
        if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { $missing += $tool }
    }
    $glslang = Get-Command glslangValidator, glslang -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if (-not $glslang) { $missing += 'glslangValidator (or glslang)' }
    if ($env:VSCMD_ARG_TGT_ARCH -ne 'x64') { $missing += 'VS x64 developer environment' }
    if (-not $WithoutLauncher) {
        if (-not $QtPrefix -or -not (Test-Path -LiteralPath (Join-Path $QtPrefix 'lib/cmake/Qt6/Qt6Config.cmake'))) {
            $missing += 'valid -QtPrefix (Qt MSVC x64), or use -WithoutLauncher'
        }
    }
    if ($missing.Count) {
        throw ('Missing prerequisites: ' + ($missing -join ', ') + '. See docs/NEONWAKE_DEVELOPMENT.md.')
    }
    $submodules = & git submodule status --recursive
    if ($LASTEXITCODE -ne 0) { throw 'Unable to inspect submodules.' }
    if (@($submodules | Where-Object { $_ -match '^[-+U]' }).Count) {
        throw 'Submodules are missing or differ from the committed pins. Run git submodule update --init --recursive.'
    }
    Write-Output 'Prerequisites and dependency revisions checked.'
    if ($CheckOnly) { return }

    $null = New-Item -ItemType Directory -Force -Path $BuildDirectory
    $versions = @('Neonwake Windows build environment')
    $versions += Invoke-Checked git @('rev-parse', 'HEAD')
    foreach ($tool in @('git', 'cmake', 'ninja', 'python', 'clang-cl')) {
        $versions += Invoke-Checked $tool @('--version')
    }
    $versions += Invoke-Checked $glslang.Source @('--version')
    $versions += "QtPrefix=$QtPrefix; WithoutLauncher=$WithoutLauncher; Jobs=$Jobs"
    $versions += $submodules
    $versions | Set-Content -LiteralPath (Join-Path $BuildDirectory 'toolchain.txt') -Encoding UTF8

    $configure = @('-S', '.', '-B', $BuildDirectory, '-G', 'Ninja',
        '-DCMAKE_BUILD_TYPE=Release', '-DBUILD_TESTING=ON',
        '-DCMAKE_C_COMPILER=clang-cl', '-DCMAKE_CXX_COMPILER=clang-cl',
        '-DKYTY_BUILD_ORIGIN=Fork', '-DKYTY_BUILD_REPOSITORY=wololo-wololo/Neonwake')
    if ($WithoutLauncher) { $configure += '-DKYTY_BUILD_LAUNCHER=OFF' }
    else { $configure += @('-DKYTY_BUILD_LAUNCHER=ON', "-DCMAKE_PREFIX_PATH=$QtPrefix") }
    Invoke-Checked cmake $configure

    $targets = @('memory_tracker_tests', 'page_manager_tests',
        'virtual_memory_allocation_tests', 'resource_tracking_tests',
        'resource_materialization_tests', 'shader_recompiler_compute_tests')
    if ($WithoutLauncher) { $targets += 'kyty_emulator' }
    else { $targets += 'launcher' }
    Invoke-Checked cmake (@('--build', $BuildDirectory, '--target') + $targets + @('--parallel', "$Jobs"))
    Invoke-Checked ctest @('--test-dir', $BuildDirectory, '--output-on-failure', '--no-tests=error',
        '-R', '^(memory_tracker|page_manager|virtual_memory_allocation|resource_tracking|resource_materialization)$')
    Write-Output 'Build and selected CPU tests completed. GPU and target-title validation remain separate.'
}
finally { Pop-Location }
