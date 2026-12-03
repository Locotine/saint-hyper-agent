import { createElement } from "react";
import { describe, expect, it } from "vitest";

import { areKeptPaneNodesEquivalent } from "./ChatPaneKeepAlive";

function DummyPane(_props: {
  label: string;
  config?: { open: boolean; count: number };
  onClick?: () => void;
  children?: unknown;
}) {
  return null;
}

const noopClickA = () => {};
const noopClickB = () => {};

describe("areKeptPaneNodesEquivalent", () => {
  it("treats freshly created equivalent JSX trees with identical plain-object props as equivalent", () => {
    const left = createElement(
      DummyPane,
      { label: "single", config: { open: true, count: 2 }, onClick: noopClickA },
      createElement("span", null, "child"),
    );
    const right = createElement(
      DummyPane,
      { label: "single", config: { open: true, count: 2 }, onClick: noopClickA },
      createElement("span", null, "child"),
    );

    expect(areKeptPaneNodesEquivalent(left, right)).toBe(true);
  });

  it("detects primitive, nested object, callback, key, and child differences", () => {
    const base = createElement(
      DummyPane,
      { label: "single", config: { open: true, count: 2 }, onClick: noopClickA },
      createElement("span", null, "child"),
    );

    expect(
      areKeptPaneNodesEquivalent(
        base,
        createElement(
          DummyPane,
          { label: "split", config: { open: true, count: 2 }, onClick: noopClickA },
          createElement("span", null, "child"),
        ),
      ),
    ).toBe(false);
    expect(
      areKeptPaneNodesEquivalent(
        base,
        createElement(
          DummyPane,
          { label: "single", config: { open: false, count: 2 }, onClick: noopClickA },
          createElement("span", null, "child"),
        ),
      ),
    ).toBe(false);
    expect(
      areKeptPaneNodesEquivalent(
        base,
        createElement(
          DummyPane,
          { label: "single", config: { open: true, count: 2 }, onClick: noopClickB },
          createElement("span", null, "child"),
        ),
      ),
    ).toBe(false);
    expect(
      areKeptPaneNodesEquivalent(
        base,
        createElement(
          DummyPane,
          { key: "k", label: "single", config: { open: true, count: 2 }, onClick: noopClickA },
          createElement("span", null, "child"),
        ),
      ),
    ).toBe(false);
    expect(
      areKeptPaneNodesEquivalent(
        base,
        createElement(
          DummyPane,
          { label: "single", config: { open: true, count: 2 }, onClick: noopClickA },
          createElement("span", null, "updated"),
        ),
      ),
    ).toBe(false);
  });
});
