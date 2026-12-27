// FILE: rust-process-launches.ts
// Purpose: Finds Rust process launches that would open a console window on Windows.

/** Programs that only exist on macOS or Linux; a launch of one never runs on Windows. */
const UNIX_ONLY_PROGRAM =
  /Command::new\(\s*"(?:\/[^"]*|ps|kill|sysctl|vm_stat|security|secret-tool|open|xdg-open|hostname|lsof|launchctl|osascript|sw_vers|uname)"\s*\)/;

/** Any of these in the launching function means the window decision was made there. */
const HIDES_THE_WINDOW =
  /\bcreation_flags\b|\bprocess_tree::|\bCREATE_NO_WINDOW\b|\bbuild_spawn_command\b|\bno_window_cmd\b/;

const FUNCTION_START =
  /^\s*(?:pub(?:\([^)]*\))? )?(?:const )?(?:async )?(?:unsafe )?(?:extern "C" )?fn (\w+)/;

export interface RustLaunch {
  readonly line: number;
  readonly functionName: string;
}

/** Everything above the file's test module; tests may open whatever they like. */
function productionLines(source: string): string[] {
  const lines = source.split(/\r?\n/);
  const tests = lines.findIndex(
    (line, index) =>
      /^#\[cfg\((?:all\()?test/.test(line) &&
      /^(?:pub(?:\(.*\))? )?mod \w+ \{/.test(lines[index + 1] ?? ""),
  );
  return tests < 0 ? lines : lines.slice(0, tests);
}

/** Whether attributes keep the function off Windows. */
function excludesWindows(attributes: string): boolean {
  return (
    /cfg\(\s*(?:unix|not\((?:windows|target_os = "windows")\)|target_os = "(?:macos|linux)")/.test(
      attributes,
    ) || /cfg\(\s*(?:all|any)\(\s*target_os = "(?:macos|linux)"/.test(attributes)
  );
}

/** Launches in `source` whose function neither hides the console window nor stays off Windows. */
export function findVisibleRustLaunches(source: string): RustLaunch[] {
  const lines = productionLines(source);
  return lines.flatMap((line, index) => {
    if (!line.includes("Command::new(") || line.trimStart().startsWith("//")) return [];
    // A long program expression wraps onto the next line.
    if (UNIX_ONLY_PROGRAM.test(`${line}${lines[index + 1] ?? ""}`)) return [];

    let start = index;
    while (start > 0 && !FUNCTION_START.test(lines[start]!)) start -= 1;
    const indent = lines[start]!.match(/^\s*/)![0];
    let end = index;
    while (end < lines.length && lines[end] !== `${indent}}`) end += 1;
    if (HIDES_THE_WINDOW.test(lines.slice(start, end).join("\n"))) return [];

    let attributes = "";
    for (let above = start - 1; above >= 0 && /^\s*(?:#\[|\/\/)/.test(lines[above]!); above -= 1) {
      attributes += lines[above];
    }
    if (excludesWindows(attributes)) return [];
    return [{ line: index + 1, functionName: lines[start]!.match(FUNCTION_START)?.[1] ?? "" }];
  });
}
