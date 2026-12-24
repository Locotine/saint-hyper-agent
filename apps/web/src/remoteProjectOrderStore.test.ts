import { ProjectId } from "@saint/contracts";
import { describe, expect, it } from "vitest";

import { moveProjectInOrder } from "./remoteProjectOrderStore";

const [a, b, c] = ["a", "b", "c"].map((id) => ProjectId.makeUnsafe(id)) as [
  ProjectId,
  ProjectId,
  ProjectId,
];

describe("moveProjectInOrder", () => {
  it("puts the dragged project where the target sits, both ways", () => {
    expect(moveProjectInOrder([a, b, c], a, c)).toEqual([b, c, a]);
    expect(moveProjectInOrder([a, b, c], c, a)).toEqual([c, a, b]);
  });

  it("returns the same list when nothing moves", () => {
    const order = [a, b];
    expect(moveProjectInOrder(order, a, a)).toBe(order);
    expect(moveProjectInOrder(order, c, a)).toBe(order);
  });
});
