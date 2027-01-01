<#
.SYNOPSIS
Builds the C test oracles only when their sources or flags change, and points
the test environment variables at them.

.EXAMPLE
.\scripts\build-oracles.ps1; cargo test --all-features

.EXAMPLE
.\scripts\build-oracles.ps1 -Differential; cargo test --all-features --test c_differential -- --ignored
#>
param(
    # Point LFS_C_ORACLE at the differential oracle, which speaks a different
    # protocol from the compatibility oracle that normally uses that variable.
    [switch]$Differential,
    [switch]$Force,
    [string]$CacheDir = (Join-Path $env:LOCALAPPDATA 'littlefs-rust-oracles')
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$lib = 'tests\c_oracle\littlefs'
$common = '/std:c11', '/DLFS_NO_DEBUG', '/DLFS_NO_WARN', '/DLFS_NO_ERROR'
$modes = '/DLFS_READONLY', '/DLFS_NO_MALLOC', '/DLFS_MULTIVERSION'

# The v1.7 data and firmware oracles need sources from outside this crate.
$oracles = @(
    @{ Name = 'compat'; Var = 'LFS_C_ORACLE'; Flags = @()
       Sources = "tests\c_oracle\oracle.c", "$lib\lfs_util.c" }
    @{ Name = 'validation'; Var = 'LFS_C_VALIDATION_ORACLE'; Flags = @()
       Sources = 'tests\c_validation_oracle.c', "$lib\lfs.c", "$lib\lfs_util.c" }
    @{ Name = 'differential'; Var = 'LFS_C_ORACLE'; Flags = @()
       Sources = "tests\oracle\oracle.c", "$lib\lfs.c", "$lib\lfs_util.c" }
    @{ Name = 'lifecycle'; Var = 'LITTLEFS_C_ORACLE'; Flags = @()
       Sources = "tests\c_oracle.c", "$lib\lfs.c", "$lib\lfs_util.c" }
    @{ Name = 'modes'; Var = 'LFS_C_MODES_ORACLE'; Flags = $modes
       Sources = "tests\c_modes_oracle.c", "$lib\lfs.c", "$lib\lfs_util.c" }
    @{ Name = 'multiversion'; Var = 'LFS_C_MULTIVERSION_ORACLE'; Flags = @('/DLFS_MULTIVERSION')
       Sources = "tests\c_oracle\oracle.c", "$lib\lfs_util.c" }
    @{ Name = 'readonly'; Var = 'LFS_C_READONLY_ORACLE'; Flags = $modes
       Sources = "tests\c_readonly_oracle.c", "$lib\lfs_util.c" }
    @{ Name = 'v1reader'; Var = 'LFS_C_V1_READER'; Flags = @()
       Sources = "tests\c_v1_reader.c", "$lib\lfs_util.c" }
    @{ Name = 'v1migration'; Var = 'LFS_C_V1_MIGRATION_ORACLE'; Flags = @()
       Sources = "tests\c_v1_migration.c", "$lib\lfs_util.c" }
    @{ Name = 'v1migration-nomalloc'; Var = 'LFS_C_V1_MIGRATION_NOALLOC_ORACLE'; Flags = @('/DLFS_NO_MALLOC')
       Sources = "tests\c_v1_migration.c", "$lib\lfs_util.c" }
)

function Find-VcVars {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        $install = & $vswhere -latest -products * `
            -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        if ($install) { return Join-Path $install 'VC\Auxiliary\Build\vcvars64.bat' }
    }
    throw 'MSVC not found: install the Visual Studio C++ build tools.'
}

# Everything an oracle may #include, plus its own sources and flags.
function Get-OracleHash($oracle) {
    $files = @($oracle.Sources | ForEach-Object { Join-Path $root $_ })
    $files += Get-ChildItem (Join-Path $root $lib) -File | Sort-Object Name | ForEach-Object FullName
    $text = (($common + $oracle.Flags) -join ' ') + "`n"
    foreach ($file in $files) {
        $text += (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash + "`n"
    }
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $bytes = $sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($text))
    -join ($bytes[0..7] | ForEach-Object { $_.ToString('x2') })
}

$vcvars = $null
foreach ($oracle in $oracles) {
    $dir = Join-Path $CacheDir "$($oracle.Name)-$(Get-OracleHash $oracle)"
    $exe = Join-Path $dir "$($oracle.Name).exe"

    if ($Force -or -not (Test-Path $exe)) {
        if (-not $vcvars) { $vcvars = Find-VcVars }
        # Unique build files keep concurrent compilers separate; publishing
        # the completed executable remains atomic within the cache directory.
        New-Item -ItemType Directory -Force $dir | Out-Null
        $prefix = Join-Path $dir "build-$PID"
        $files = @()
        $objects = @()
        try {
            $index = 0
            foreach ($source in $oracle.Sources) {
                $object = "$prefix-$index.obj"
                $response = "$prefix-$index.rsp"
                $files += $object, $response
                $arguments = @('/nologo', '/w', '/c') + $common + $oracle.Flags
                $arguments += "/I`"$(Join-Path $root $lib)`""
                $arguments += "/Fo`"$object`""
                $arguments += "`"$(Join-Path $root $source)`""
                Set-Content -LiteralPath $response -Value $arguments
                $log = & $env:ComSpec /c "call `"$vcvars`" >nul && cl @`"$response`""
                if ($LASTEXITCODE -ne 0) { throw "Building the $($oracle.Name) oracle failed:`n$($log -join "`n")" }
                $objects += $object
                $index++
            }
            $output = "$prefix-out.exe"
            $response = "$prefix-link.rsp"
            $files += $output, $response
            $arguments = @('/nologo', "/Fe`"$output`"")
            $arguments += $objects | ForEach-Object { "`"$_`"" }
            Set-Content -LiteralPath $response -Value $arguments
            $log = & $env:ComSpec /c "call `"$vcvars`" >nul && cl @`"$response`""
            if ($LASTEXITCODE -ne 0) { throw "Linking the $($oracle.Name) oracle failed:`n$($log -join "`n")" }
            try { Move-Item -LiteralPath $output $exe -Force }
            catch { if (-not (Test-Path $exe)) { throw } }
            Write-Host "built  $($oracle.Name)"
        }
        finally { $files | ForEach-Object { Remove-Item -LiteralPath $_ -Force -ErrorAction SilentlyContinue } }
    }
    else { Write-Host "cached $($oracle.Name)" }

    $isDifferential = $oracle.Name -eq 'differential'
    if ($oracle.Var -ne 'LFS_C_ORACLE' -or $isDifferential -eq $Differential.IsPresent) {
        Set-Item "env:$($oracle.Var)" $exe
    }
}
