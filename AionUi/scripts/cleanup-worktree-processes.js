/**
 * @license
 * Copyright 2026 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

const { spawnSync } = require('child_process');
const fs = require('fs');
const path = require('path');

const CLEANUP_PS_SCRIPT = [
  "$ErrorActionPreference = 'Stop'",
  "$rawPrefix = [Environment]::GetEnvironmentVariable('AIONUI_CLEANUP_TARGET_PREFIX')",
  'if ([string]::IsNullOrWhiteSpace($rawPrefix)) { throw "Missing AIONUI_CLEANUP_TARGET_PREFIX" }',
  "$prefix = [IO.Path]::GetFullPath($rawPrefix).TrimEnd('\\', '/') + '\\'",
  '$killed = 0',
  '$failed = 0',
  '$unverifiable = 0',
  'foreach ($rec in @(Get-CimInstance Win32_Process -ErrorAction Stop)) {',
  '  if ([int]$rec.ProcessId -eq $PID) { continue }',
  '  if (-not $rec.ExecutablePath) { continue }',
  '  $exeFull = [IO.Path]::GetFullPath($rec.ExecutablePath)',
  '  if (-not $exeFull.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) { continue }',
  '  if (-not $rec.CreationDate) { $unverifiable++; continue }',
  '  $proc = Get-Process -Id ([int]$rec.ProcessId) -ErrorAction SilentlyContinue',
  '  if (-not $proc) { continue }',
  '  try {',
  '    if ($proc.HasExited) { continue }',
  '    $modPath = $null',
  '    $actualTicks = $null',
  '    try {',
  '      $modPath = [IO.Path]::GetFullPath($proc.MainModule.FileName)',
  '      $actualTicks = $proc.StartTime.ToUniversalTime().Ticks',
  '    } catch {',
  '      if (-not $proc.HasExited) { $unverifiable++ }',
  '      continue',
  '    }',
  '    $expectedTicks = $rec.CreationDate.ToUniversalTime().Ticks',
  '    if ($modPath -ieq $exeFull -and [Math]::Abs($actualTicks - $expectedTicks) -le 100000) {',
  '      try {',
  '        $proc.Kill()',
  '        $exited = $proc.WaitForExit(5000)',
  '        if ($exited -or $proc.HasExited) { $killed++ } else { $failed++ }',
  '      } catch {',
  '        if ($proc.HasExited) { $killed++ } else { $failed++ }',
  '      }',
  '    }',
  '  } finally { $proc.Dispose() }',
  '}',
  'Write-Output (ConvertTo-Json @{ killed = $killed; failed = $failed; unverifiable = $unverifiable } -Compress)',
].join('\n');

/**
 * Safely terminate only lingering processes whose executable path resides strictly
 * within `targetDir` (verified by exact normalized directory prefix + PID + CreationDate).
 * Passes the normalized directory prefix out-of-band via environment variable so backslashes
 * and PowerShell special characters (`$`, quotes, backticks) are never interpolated into code.
 * Separately accounts for `killed` (confirmed exited), `failed` (kill/wait timed out),
 * and `unverifiable` (matched path prefix whose live module/start-time could not be verified).
 *
 * @param {string} targetDir
 * @param {{ platform?: NodeJS.Platform; spawnSyncImpl?: typeof spawnSync; existsSyncImpl?: typeof fs.existsSync }} [options]
 * @returns {{ ok: boolean; killed: number; failed: number; unverifiable: number; resolvedPrefix?: string; error?: string }}
 */
function terminateProcessesUnderDirectory(targetDir, options = {}) {
  const platform = options.platform ?? process.platform;
  const spawnImpl = options.spawnSyncImpl ?? spawnSync;
  const existsImpl = options.existsSyncImpl ?? fs.existsSync;

  if (platform !== 'win32' || !targetDir || !existsImpl(targetDir)) {
    return { ok: true, killed: 0, failed: 0, unverifiable: 0 };
  }

  const resolvedPrefix = path.win32.resolve(targetDir).replace(/[\\/]+$/, '') + '\\';
  const res = spawnImpl('powershell.exe', ['-NoLogo', '-NoProfile', '-NonInteractive', '-Command', CLEANUP_PS_SCRIPT], {
    encoding: 'utf8',
    env: {
      ...process.env,
      AIONUI_CLEANUP_TARGET_PREFIX: resolvedPrefix,
    },
  });

  if (res.error) {
    return {
      ok: false,
      killed: 0,
      failed: 0,
      unverifiable: 0,
      resolvedPrefix,
      error: res.error.message || String(res.error),
    };
  }

  if (res.status !== 0) {
    const detail = String(res.stderr || res.stdout || `exit status ${res.status}`).trim();
    return {
      ok: false,
      killed: 0,
      failed: 0,
      unverifiable: 0,
      resolvedPrefix,
      error: detail || `PowerShell exited with status ${res.status}`,
    };
  }

  const lines = String(res.stdout || '')
    .trim()
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
  const lastLine = lines.at(-1) ?? '';

  let parsed = null;
  try {
    parsed = JSON.parse(lastLine);
  } catch {
    parsed = null;
  }

  if (
    !parsed ||
    typeof parsed !== 'object' ||
    !Number.isInteger(parsed.killed) ||
    parsed.killed < 0 ||
    !Number.isInteger(parsed.failed) ||
    parsed.failed < 0 ||
    !Number.isInteger(parsed.unverifiable) ||
    parsed.unverifiable < 0
  ) {
    return {
      ok: false,
      killed: 0,
      failed: 0,
      unverifiable: 0,
      resolvedPrefix,
      error: `Unexpected PowerShell output: ${JSON.stringify(res.stdout)}`,
    };
  }

  const ok = parsed.failed === 0 && parsed.unverifiable === 0;
  return {
    ok,
    killed: parsed.killed,
    failed: parsed.failed,
    unverifiable: parsed.unverifiable,
    resolvedPrefix,
    ...(ok
      ? {}
      : {
          error: `Process cleanup incomplete (killed=${parsed.killed}, failed=${parsed.failed}, unverifiable=${parsed.unverifiable})`,
        }),
  };
}

module.exports = {
  CLEANUP_PS_SCRIPT,
  terminateProcessesUnderDirectory,
};
