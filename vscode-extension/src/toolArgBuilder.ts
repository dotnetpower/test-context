import { homedir } from 'node:os';
import { isAbsolute, posix, resolve, sep } from 'node:path';

import {
  extractWslUncDistribution,
  isExistingDirectory,
  isExistingFile,
  RootResolutionError,
} from './pathContainment.js';
import {
  cleanTargetString,
  normalizeTargetForRoot,
  stripLineAndNodeSuffix,
  toPosixPathIfPossible,
} from './targetPath.js';
import type { JsonValue } from './types.js';

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

const PLURAL_LIST_KEYS = new Set(['targets', 'files', 'pytest_args', 'args', 'extra_args', 'extraArgs']);

const MAX_STRING_ARRAY_ITEMS = 4096;

function extractStringArray(value: unknown, allowCommaSplit = true): string[] {
  if (Array.isArray(value)) {
    const out: string[] = [];
    for (const item of value) {
      if (out.length >= MAX_STRING_ARRAY_ITEMS) {
        break;
      }
      if (typeof item === 'string') {
        const trimmed = item.trim();
        if (trimmed.length > 0) {
          out.push(trimmed);
        }
      }
    }
    return out;
  }
  if (typeof value === 'string') {
    const trimmed = value.trim();
    if (!trimmed) {
      return [];
    }
    if (allowCommaSplit && trimmed.includes(',') && !trimmed.startsWith('[')) {
      const out: string[] = [];
      for (const part of trimmed.split(',')) {
        if (out.length >= MAX_STRING_ARRAY_ITEMS) {
          break;
        }
        const p = part.trim();
        if (p.length > 0) {
          out.push(p);
        }
      }
      return out;
    }
    return [trimmed];
  }
  return [];
}

function collectAliasStrings(
  rec: Record<string, unknown>,
  keys: readonly string[],
  deduplicate = true,
): string[] {
  const out: string[] = [];
  const seen = deduplicate ? new Set<string>() : undefined;
  for (const key of keys) {
    // Only split scalar strings on commas for plural keys (`targets`, `files`, `args`),
    // never for singular file-path keys (`file`, `path`) so filenames containing commas work.
    const allowCommaSplit = PLURAL_LIST_KEYS.has(key);
    for (const item of extractStringArray(rec[key], allowCommaSplit)) {
      if (!seen) {
        out.push(item);
      } else if (!seen.has(item)) {
        seen.add(item);
        out.push(item);
      }
    }
  }
  return out;
}

export function extractRawRootInput(input: unknown): string | undefined {
  if (!isRecord(input)) {
    return undefined;
  }
  for (const key of [
    'root',
    'workspace',
    'workspaceRoot',
    'workspace_root',
    'cwd',
    'project',
    'repo',
  ] as const) {
    const val = input[key];
    if (typeof val === 'string') {
      const trimmed = val.trim();
      if (trimmed.length > 0) {
        if (/[\0\r\n]/u.test(trimmed)) {
          throw new RootResolutionError('Invalid root path containing NUL or control newline byte.');
        }
        return trimmed;
      }
    }
  }
  return undefined;
}

export function extractInputPathHints(input: unknown): string[] {
  if (!isRecord(input)) {
    return [];
  }
  const raw = collectAliasStrings(input, [
    'file',
    'path',
    'filePath',
    'file_path',
    'filepath',
    'relative_path',
    'relativePath',
    'target',
    'target_file',
    'targetFile',
    'uri',
    'targets',
    'files',
  ]);
  const hints: string[] = [];
  for (const item of raw) {
    // Preserve distro-qualified WSL URIs/UNC paths, percent-encoded `#` URIs (`%23`), AND
    // relative paths containing `::`, `#`, or `:` (which could be literal filenames such as
    // `tests/foo::bar.py`, `tests/foo.py#L10`, or `tests/foo.py:10` that need root-relative
    // probing against candidate roots before suffix stripping).
    const trimmed = item.trim();
    const isColonPath =
      trimmed.includes(':') &&
      !/^[A-Za-z]:[\\/]/u.test(trimmed) &&
      !/^[A-Za-z][A-Za-z0-9+.-]*:\/\//u.test(trimmed);
    const keepRawUri =
      Boolean(extractWslUncDistribution(trimmed)) ||
      trimmed.includes('::') ||
      trimmed.includes('#') ||
      isColonPath ||
      (/^(?:file|vscode-remote|vscode-file|vscode-userdata|vscode-insiders|cursor|windsurf|vscodium|git):\/\//iu.test(
        trimmed,
      ) &&
        trimmed.toLowerCase().includes('%23'));
    const hint = keepRawUri ? trimmed : stripLineAndNodeSuffix(trimmed);
    if (hint && !hints.includes(hint)) {
      hints.push(hint);
    }
  }
  return hints;
}

function pathExistsForProbe(
  root: string,
  relPosix: string,
  wslDistribution?: string,
): boolean {
  const isPosixRoot = root.startsWith('/');
  const rootTrimmed = (isPosixRoot ? root : root.replace(/\\/gu, '/')).replace(/\/+$/u, '');
  if (isPosixRoot) {
    const fullPosix = `${rootTrimmed}/${relPosix}`;
    if (process.platform === 'win32') {
      if (!wslDistribution) {
        return false;
      }
      const uncPath = `\\\\wsl.localhost\\${wslDistribution}${fullPosix.replace(/\//gu, '\\')}`;
      return isExistingFile(uncPath) || isExistingDirectory(uncPath);
    }
    return isExistingFile(fullPosix) || isExistingDirectory(fullPosix);
  }
  const nativePath = resolve(root, relPosix.replace(/\//gu, sep));
  return isExistingFile(nativePath) || isExistingDirectory(nativePath);
}

function isSubpathExistingFile(
  root: string,
  relPosix: string,
  wslDistribution?: string,
): boolean {
  const isPosixRoot = root.startsWith('/');
  const rootTrimmed = (isPosixRoot ? root : root.replace(/\\/gu, '/')).replace(/\/+$/u, '');
  if (isPosixRoot) {
    const fullPosix = `${rootTrimmed}/${relPosix}`;
    if (process.platform === 'win32') {
      if (!wslDistribution) {
        return false;
      }
      const uncPath = `\\\\wsl.localhost\\${wslDistribution}${fullPosix.replace(/\//gu, '\\')}`;
      return isExistingFile(uncPath);
    }
    return isExistingFile(fullPosix);
  }
  const nativePath = resolve(root, relPosix.replace(/\//gu, sep));
  return isExistingFile(nativePath);
}

function expandTildeIfNative(raw: string, root?: string | null): string {
  if (raw !== '~' && !raw.startsWith('~/') && !raw.startsWith('~\\')) {
    return raw;
  }
  // Never expand `~` on Windows when targeting a WSL POSIX root (homedir() is C:\Users\...).
  if (process.platform === 'win32' && root?.startsWith('/')) {
    return raw;
  }
  const home = homedir();
  if (!home) {
    return raw;
  }
  return raw === '~' ? home : `${home.replace(/[\\/]+$/u, '')}/${raw.slice(2)}`;
}

export function extractSubdirPrefixFromRawRoot(
  rawRoot: string | undefined,
  root: string | null | undefined,
  wslDistribution?: string,
): string | undefined {
  if (!rawRoot || !root) {
    return undefined;
  }
  const expandedRaw = expandTildeIfNative(rawRoot.trim(), root);
  const cleanedRaw = cleanTargetString(expandedRaw);
  const hasSubtargetSyntax =
    cleanedRaw.includes('::') ||
    cleanedRaw.includes('#') ||
    stripLineAndNodeSuffix(cleanedRaw, wslDistribution) !== cleanedRaw;
  if (hasSubtargetSyntax) {
    return undefined;
  }

  const isPosixRoot = root.startsWith('/');
  const rootTrimmed = (isPosixRoot ? root : root.replace(/\\/gu, '/')).replace(/\/+$/u, '');
  const rootName = posix.basename(rootTrimmed);

  let candidatePosix = cleanedRaw.replace(/\\/gu, '/').replace(/\/+$/u, '');
  if (isPosixRoot) {
    const mapped = toPosixPathIfPossible(expandedRaw, wslDistribution);
    if (mapped) {
      candidatePosix = mapped.replace(/\/+$/u, '');
    }
  }

  let subRel: string | undefined;
  if (candidatePosix.startsWith(`${rootTrimmed}/`)) {
    subRel = normalizeTargetForRoot(root, expandedRaw, wslDistribution, false);
  } else if (
    !candidatePosix.startsWith('/') &&
    !/^[a-zA-Z]:\//u.test(candidatePosix) &&
    rootName &&
    candidatePosix.startsWith(`${rootName}/`)
  ) {
    const rawRest = candidatePosix.slice(rootName.length + 1).replace(/^\/+|\/+$/gu, '');
    if (rawRest.split('/').includes('..')) {
      return undefined;
    }
    subRel = posix.normalize(rawRest).replace(/^\/+|\/+$/gu, '');
  }

  if (
    !subRel ||
    subRel === '.' ||
    subRel.startsWith('/') ||
    subRel.startsWith('..') ||
    subRel.split('/').includes('..')
  ) {
    return undefined;
  }
  if (isSubpathExistingFile(root, subRel, wslDistribution)) {
    return undefined;
  }
  return subRel;
}

function isAbsoluteOrUriTarget(rawTarget: string, wslDistribution?: string): boolean {
  const cleaned = cleanTargetString(rawTarget).trim();
  if (!cleaned) {
    return false;
  }
  if (
    cleaned.startsWith('/') ||
    cleaned.startsWith('\\\\') ||
    cleaned.startsWith('//') ||
    /^[a-zA-Z]:[\\/]/u.test(cleaned) ||
    /^[a-zA-Z][a-zA-Z0-9+.-]*:\/\//u.test(cleaned) ||
    isAbsolute(cleaned)
  ) {
    return true;
  }
  return Boolean(toPosixPathIfPossible(rawTarget, wslDistribution));
}

export function rebaseTargetFromSubdir(
  root: string | null | undefined,
  rawRoot: string | undefined,
  rawTarget: string,
  wslDistribution?: string,
  includeNodeId = true,
): string {
  const normalized = normalizeTargetForRoot(root, rawTarget, wslDistribution, includeNodeId);
  if (!root || !rawRoot) {
    return normalized;
  }
  const subRel = extractSubdirPrefixFromRawRoot(rawRoot, root, wslDistribution);
  if (!subRel) {
    return normalized;
  }
  if (isAbsoluteOrUriTarget(rawTarget, wslDistribution)) {
    return normalized;
  }

  let relFile = normalized;
  let nodePart: string | undefined;
  if (includeNodeId && normalized.includes('::')) {
    const idx = normalized.indexOf('::');
    const candFile = normalized.slice(0, idx);
    const candNode = normalized.slice(idx + 2);
    if (!pathExistsForProbe(root, `${subRel}/${normalized}`, wslDistribution)) {
      relFile = candFile;
      nodePart = candNode;
    }
  }
  const withNode = (p: string): string => (nodePart ? `${p}::${nodePart}` : p);

  const trimmedRel = relFile.replace(/^(?:\.\/)+/u, '').replace(/\/+$/u, '');
  if (!trimmedRel || trimmedRel === '.') {
    return withNode(subRel);
  }
  if (trimmedRel.split('/').includes('..')) {
    const joined = posix.normalize(`${subRel}/${trimmedRel}`);
    if (joined !== '..' && !joined.startsWith('../') && !joined.startsWith('/')) {
      return withNode(joined);
    }
    return normalized;
  }
  if (pathExistsForProbe(root, `${subRel}/${trimmedRel}`, wslDistribution)) {
    return withNode(`${subRel}/${trimmedRel}`);
  }
  if (trimmedRel === subRel || trimmedRel.startsWith(`${subRel}/`)) {
    return normalized;
  }
  if (pathExistsForProbe(root, trimmedRel, wslDistribution)) {
    return normalized;
  }
  if (trimmedRel.includes('/') || trimmedRel.includes('.')) {
    return withNode(`${subRel}/${trimmedRel}`);
  }
  return normalized;
}

function inferSubpathTargetFromRoot(
  input: unknown,
  root: string | null | undefined,
  preserveNodeId: boolean,
  wslDistribution?: string,
  allowDirectory = true,
): string | undefined {
  const rawRoot = extractRawRootInput(input);
  if (!rawRoot || !root) {
    return undefined;
  }
  const expandedRaw = expandTildeIfNative(rawRoot, root);
  const subDirRel = extractSubdirPrefixFromRawRoot(expandedRaw, root, wslDistribution);
  if (subDirRel) {
    return allowDirectory ? subDirRel : undefined;
  }
  const cleanedRaw = cleanTargetString(expandedRaw).replace(/\\/gu, '/').replace(/\/+$/u, '');
  const rootTrimmed = root.replace(/\\/gu, '/').replace(/\/+$/u, '');
  let candidatePosix = cleanedRaw;
  if (rootTrimmed.startsWith('/')) {
    const mapped = toPosixPathIfPossible(expandedRaw, wslDistribution);
    if (mapped) {
      candidatePosix = mapped.replace(/\/+$/u, '');
    }
  }
  const rootName = posix.basename(rootTrimmed);
  if (
    !candidatePosix.startsWith('/') &&
    !/^[a-zA-Z]:\//u.test(candidatePosix) &&
    rootName &&
    candidatePosix.startsWith(`${rootName}/`)
  ) {
    const restRaw = candidatePosix.slice(rootName.length + 1).replace(/^\/+|\/+$/gu, '');
    const filePart = restRaw.split('::')[0] ?? restRaw;
    if (filePart && !filePart.split('/').includes('..')) {
      return preserveNodeId ? restRaw : filePart;
    }
    return undefined;
  }
  if (!candidatePosix.startsWith(`${rootTrimmed}/`)) {
    return undefined;
  }
  const rel = normalizeTargetForRoot(root, expandedRaw, wslDistribution, preserveNodeId);
  if (!rel || rel === '.' || rel.startsWith('/')) {
    return undefined;
  }
  return rel;
}

export function buildRunArguments(
  input: unknown,
  root?: string | null,
  wslDistribution?: string,
): Record<string, JsonValue> {
  const rec = isRecord(input) ? input : {};
  const rawTargets = collectAliasStrings(rec, [
    'targets',
    'files',
    'file',
    'target',
    'path',
    'filePath',
    'file_path',
    'filepath',
    'relative_path',
    'relativePath',
    'target_file',
    'targetFile',
    'uri',
  ]);
  const rawRoot = extractRawRootInput(rec);
  let targets: string[];
  if (rawTargets.length > 0) {
    targets = rawTargets.map((t) => rebaseTargetFromSubdir(root, rawRoot, t, wslDistribution, true));
  } else {
    const inferred = inferSubpathTargetFromRoot(rec, root, true, wslDistribution, true);
    targets = inferred ? [inferred] : [];
  }
  // Never deduplicate CLI arguments (`["-o", "a=1", "-o", "b=2"]` requires repeated flags).
  const pytestArgs = collectAliasStrings(
    rec,
    ['pytest_args', 'args', 'extra_args', 'extraArgs'],
    false,
  );
  const args: Record<string, JsonValue> = {
    targets,
    rerun_failed: typeof rec.rerun_failed === 'boolean' ? rec.rerun_failed : true,
    no_cache: typeof rec.no_cache === 'boolean' ? rec.no_cache : false,
    pytest_args: pytestArgs,
  };
  const ruffFix = rec.ruff_fix ?? rec.fix ?? rec.lint_fix ?? rec.lintFix;
  if (ruffFix === true) {
    args.ruff_fix = true;
  }
  const kVal = rec.k ?? rec.filter ?? rec.test_filter ?? rec.testFilter ?? rec.pattern;
  if (typeof kVal === 'string' && kVal.trim().length > 0) {
    args.k = kVal;
  }
  const markVal = rec.mark ?? rec.marker ?? rec.markers;
  if (typeof markVal === 'string' && markVal.trim().length > 0) {
    args.mark = markVal;
  }
  const langVal = rec.language_filter ?? rec.language ?? rec.lang ?? rec.languageFilter ?? rec.ecosystem;
  if (typeof langVal === 'string' && langVal.trim().length > 0) {
    args.language_filter = langVal.trim().toLowerCase();
  }
  return args;
}

export function buildAffectedArguments(
  input: unknown,
  root?: string | null,
  wslDistribution?: string,
): Record<string, JsonValue> {
  const rec = isRecord(input) ? input : {};
  const rawFiles = collectAliasStrings(rec, [
    'files',
    'targets',
    'target',
    'file',
    'path',
    'filePath',
    'file_path',
    'filepath',
    'relative_path',
    'relativePath',
    'target_file',
    'targetFile',
    'uri',
  ]);
  const rawRoot = extractRawRootInput(rec);
  let files: string[];
  if (rawFiles.length > 0) {
    files = rawFiles.map((f) => rebaseTargetFromSubdir(root, rawRoot, f, wslDistribution, false));
  } else {
    const inferred = inferSubpathTargetFromRoot(rec, root, false, wslDistribution, false);
    files = inferred ? [inferred] : [];
  }
  return {
    files,
    git_diff: typeof rec.git_diff === 'boolean' ? rec.git_diff : true,
  };
}

export function buildGraphArguments(
  input: unknown,
  root?: string | null,
  wslDistribution?: string,
): Record<string, JsonValue> {
  const rec = isRecord(input) ? input : {};
  const candidates = collectAliasStrings(rec, [
    'file',
    'path',
    'filePath',
    'file_path',
    'filepath',
    'relative_path',
    'relativePath',
    'target',
    'target_file',
    'targetFile',
    'uri',
    'files',
    'targets',
  ]);
  const rawRoot = extractRawRootInput(rec);
  const firstCandidate = candidates[0];
  const normalized =
    firstCandidate !== undefined
      ? rebaseTargetFromSubdir(root, rawRoot, firstCandidate, wslDistribution, false)
      : (inferSubpathTargetFromRoot(rec, root, false, wslDistribution, false) ?? '');
  return {
    file: normalized,
  };
}

export function buildInvalidateArguments(
  input: unknown,
  root?: string | null,
  wslDistribution?: string,
): Record<string, JsonValue> {
  const rec = isRecord(input) ? input : {};
  const rawFiles = collectAliasStrings(rec, [
    'files',
    'targets',
    'target',
    'file',
    'path',
    'filePath',
    'file_path',
    'filepath',
    'relative_path',
    'relativePath',
    'target_file',
    'targetFile',
    'uri',
  ]);
  const rawRoot = extractRawRootInput(rec);
  let files: string[];
  if (rawFiles.length > 0) {
    files = rawFiles.map((f) => rebaseTargetFromSubdir(root, rawRoot, f, wslDistribution, false));
  } else {
    const inferred = inferSubpathTargetFromRoot(rec, root, false, wslDistribution, true);
    files = inferred ? [inferred] : [];
  }
  return {
    files,
  };
}
