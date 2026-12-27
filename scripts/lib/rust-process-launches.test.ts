import { describe, expect, it } from "vitest";

import { findVisibleRustLaunches } from "./rust-process-launches.ts";

const names = (source: string) =>
  findVisibleRustLaunches(source).map((launch) => launch.functionName);

describe("findVisibleRustLaunches", () => {
  it("reports a launch that would open a console window on Windows", () => {
    const source = `
pub async fn run_git(dir: &Path) {
    let out = Command::new("git").current_dir(dir).output();
}
`;
    expect(findVisibleRustLaunches(source)).toEqual([{ line: 3, functionName: "run_git" }]);
  });

  it("judges each function by itself", () => {
    const source = `
fn hidden() {
    let mut cmd = Command::new("git");
    cmd.creation_flags(CREATE_NO_WINDOW);
}

fn visible() {
    let mut cmd = Command::new("git");
}
`;
    expect(names(source)).toEqual(["visible"]);
  });

  it("accepts launches that never run on Windows", () => {
    const source = `
#[cfg(target_os = "macos")]
fn mac() {
    Command::new(helper).spawn();
}

#[cfg(not(windows))]
fn elsewhere() {
    Command::new(shell).spawn();
}

fn unix_program() {
    Command::new("/usr/bin/open").spawn();
}

#[cfg(windows)]
fn windows() {
    Command::new("taskkill").spawn();
}
`;
    expect(names(source)).toEqual(["windows"]);
  });

  it("ignores comments and the test module", () => {
    const source = `
// Command::new("git") in prose
#[cfg(test)]
mod tests {
    fn fixture() {
        Command::new("git").output();
    }
}
`;
    expect(names(source)).toEqual([]);
  });
});
