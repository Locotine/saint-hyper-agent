// FILE: terminalInputNormalization.ts
// Purpose: Normalizes non-breaking space characters on terminal input into ASCII spaces.
// Layer: Terminal runtime utility
// Exports: normalizeTerminalInputData, normalizeTerminalImeCommitData

// Non-breaking space variants (e.g. Shift/Alt+Space on XKB/macOS, IME commits, or HTML/chat
// clipboard pastes) render identically to ASCII space in xterm.js but break POSIX shell word
// splitting (`bash: git\u00a0pull: command not found`, while xterm selection silently rewrites
// U+00A0 back to 0x20). Normalize them to standard ASCII space before writing to the PTY.
const NON_BREAKING_TERMINAL_SPACES_PATTERN = /[\u00a0\u2007\u202f]/g;

export function normalizeTerminalInputData(data: string): string {
  return NON_BREAKING_TERMINAL_SPACES_PATTERN.test(data)
    ? data.replace(NON_BREAKING_TERMINAL_SPACES_PATTERN, " ")
    : data;
}

// IME commits (fcitx5-lotus, ibus-unikey, ...) may arrive in decomposed form (base letter plus
// combining tone marks). Shell line editors count every code point as one column/character, so a
// single IME-issued Backspace would only strip the tone mark. Compose them before writing.
// Only applied to IME commits: pasted text keeps its exact bytes (e.g. NFD file names).
const NON_ASCII_PATTERN = /[\u0080-\uffff]/;

export function normalizeTerminalImeCommitData(data: string): string {
  const spaced = normalizeTerminalInputData(data);
  return NON_ASCII_PATTERN.test(spaced) ? spaced.normalize("NFC") : spaced;
}
