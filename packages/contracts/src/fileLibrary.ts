// FILE: fileLibrary.ts
// Purpose: Library contracts - the pictures, PDFs and other files of every chat in one list.
// Layer: Shared contracts (server, web)

import { Schema } from "effect";

import {
  IsoDateTime,
  MessageId,
  NonNegativeInt,
  ProjectId,
  ThreadId,
  TrimmedNonEmptyString,
} from "./baseSchemas";

export const FileLibraryKind = Schema.Literals(["image", "pdf", "file"]);
export type FileLibraryKind = typeof FileLibraryKind.Type;

export const FileLibraryListInput = Schema.Struct({
  kind: Schema.optional(FileLibraryKind),
  /** Matches the file name and the chat title. */
  search: Schema.optional(Schema.String),
  limit: Schema.optional(NonNegativeInt),
  /** `nextCursor` of the page before. */
  cursor: Schema.optional(Schema.Int),
});
export type FileLibraryListInput = typeof FileLibraryListInput.Type;

export const FileLibraryItem = Schema.Struct({
  id: TrimmedNonEmptyString,
  kind: FileLibraryKind,
  name: Schema.String,
  sizeBytes: NonNegativeInt,
  origin: Schema.Literals(["user", "agent"]),
  /** Set for a file attached to a message. */
  attachmentId: Schema.optional(TrimmedNonEmptyString),
  /** Set for a file on this computer that a reply links to. */
  path: Schema.optional(TrimmedNonEmptyString),
  /** The folder the chat works in. */
  folder: Schema.NullOr(Schema.String),
  threadId: ThreadId,
  threadTitle: Schema.String,
  projectId: ProjectId,
  messageId: MessageId,
  createdAt: IsoDateTime,
});
export type FileLibraryItem = typeof FileLibraryItem.Type;

export const FileLibraryListResult = Schema.Struct({
  items: Schema.Array(FileLibraryItem),
  /** Null at the end. A page can be empty and still have more after it. */
  nextCursor: Schema.NullOr(Schema.Int),
});
export type FileLibraryListResult = typeof FileLibraryListResult.Type;
