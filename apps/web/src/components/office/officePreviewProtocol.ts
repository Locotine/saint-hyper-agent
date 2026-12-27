import type { OfficePreviewKind } from "@saint/shared/localPreviewFiles";
import type { PreviewFailure } from "./previewFailure";

/** The largest document that opens without the reader asking for it. */
export const OFFICE_PREVIEW_MAX_BYTES = 50 * 1024 * 1024;
export const OFFICE_PREVIEW_MAX_ROWS = 250_000;
export const OFFICE_PREVIEW_MAX_COLUMNS = 1024;

/** Workbook settings used by the preview worker. */
export type WorkbookView = {
  /** The default cell style's widest digit, in CSS pixels. */
  readonly digitWidth: number;
  /** The theme's heading and body fonts, which chart text names as `+mj-lt` and `+mn-lt`. */
  readonly themeFonts: { readonly major: string; readonly minor: string };
};

export type OfficeWorkerRequest = {
  readonly kind: OfficePreviewKind;
  readonly bytes: ArrayBuffer;
};

export type PreparedOfficeFile = {
  readonly bytes: ArrayBuffer;
  readonly truncated: boolean;
  /** For a workbook; undefined for other files. */
  readonly view: WorkbookView | undefined;
};

export type OfficeWorkerResult =
  | ({ readonly type: "ready" } & PreparedOfficeFile)
  | ({ readonly type: "error" } & PreviewFailure);
