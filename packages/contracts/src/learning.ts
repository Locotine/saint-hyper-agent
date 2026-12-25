// FILE: learning.ts
// Purpose: Learn contracts - the learning folder and the learner's progress in it.
// Layer: Shared contracts (server, web)

import { Schema } from "effect";

import { IsoDateTime, TrimmedNonEmptyString } from "./baseSchemas";

export const LearningInput = Schema.Struct({});
export type LearningInput = typeof LearningInput.Type;

/** A progress file the tutor keeps for one topic. */
export const LearningTopic = Schema.Struct({
  /** The file's name in the learning folder. */
  name: TrimmedNonEmptyString,
  title: TrimmedNonEmptyString,
  /** Where the learner is, when the file says so. */
  step: Schema.NullOr(TrimmedNonEmptyString),
  updatedAt: IsoDateTime,
});
export type LearningTopic = typeof LearningTopic.Type;

export const LearningStatus = Schema.Struct({
  folder: TrimmedNonEmptyString,
  topics: Schema.Array(LearningTopic),
});
export type LearningStatus = typeof LearningStatus.Type;
