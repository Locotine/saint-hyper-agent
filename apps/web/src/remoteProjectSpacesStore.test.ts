import { ProjectId, SpaceId } from "@saint/contracts";
import { scopeProject, sshHostId } from "@saint/shared/hostId";
import { beforeEach, describe, expect, it } from "vitest";

import {
  isRemoteProjectInSpace,
  knownSpace,
  useRemoteProjectSpacesStore,
} from "./remoteProjectSpacesStore";

const HOST = sshHostId("a1b2c3d4");
const PROJECT = scopeProject(HOST, ProjectId.makeUnsafe("project-1"));
const WORK = SpaceId.makeUnsafe("work");
const HOME = SpaceId.makeUnsafe("home");
const SPACES = [{ id: WORK }, { id: HOME }];

describe("the Spaces of a host's projects", () => {
  beforeEach(() => useRemoteProjectSpacesStore.setState({ spaceByProjectId: {} }));

  it("lists an unfiled project in every Space and a filed one only in its own", () => {
    expect(isRemoteProjectInSpace(undefined, WORK, SPACES)).toBe(true);
    expect(isRemoteProjectInSpace(undefined, null, SPACES)).toBe(true);
    expect(isRemoteProjectInSpace(WORK, WORK, SPACES)).toBe(true);
    expect(isRemoteProjectInSpace(WORK, HOME, SPACES)).toBe(false);
    expect(isRemoteProjectInSpace(null, null, SPACES)).toBe(true);
    expect(isRemoteProjectInSpace(null, WORK, SPACES)).toBe(false);
  });

  it("treats a project filed in a deleted Space as unfiled, so it cannot get lost", () => {
    const deleted = SpaceId.makeUnsafe("deleted");
    expect(knownSpace(deleted, SPACES)).toBeUndefined();
    expect(isRemoteProjectInSpace(deleted, WORK, SPACES)).toBe(true);
  });

  it("files and unfiles a project", () => {
    const { fileProject } = useRemoteProjectSpacesStore.getState();
    fileProject(PROJECT, WORK);
    expect(useRemoteProjectSpacesStore.getState().spaceByProjectId).toEqual({ [PROJECT]: WORK });
    fileProject(PROJECT, undefined);
    expect(useRemoteProjectSpacesStore.getState().spaceByProjectId).toEqual({});
  });
});
