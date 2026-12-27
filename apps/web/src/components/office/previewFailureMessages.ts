import { isPreviewError, type PreviewFailure } from "./previewFailure";
import { isZipError, ZIP_ERROR_MESSAGES } from "./zipError";

const PREVIEW_FAILURE_MESSAGES = {
  ...ZIP_ERROR_MESSAGES,
  "office-compound-file":
    "This file is password-protected or in an older Office format (.doc, .xls, .ppt).",
  "document-unavailable": "This file is unavailable.",
  "document-too-large": "This file is too large to preview.",
  "parse-failed": "Could not parse this file.",
  "office-xml-declarations": "This document contains unsupported XML declarations.",
  "word-xml-nesting": "This Word document has excessive XML nesting.",
  "word-section-markup": "This Word document has too much section markup.",
  "word-limited-section-markup": "Preview limited: this Word document has too much section markup.",
  "word-no-body": "This Word document has no readable body.",
  "word-limited-aliased-part": "Preview limited: this Word document has an aliased document part.",
  "word-limited-relationship":
    "Preview limited: this Word document has an unsupported document relationship.",
  "word-limited-xml-nesting": "Preview limited: this Word document has excessive XML nesting.",
  "word-limited-archive-paths":
    "Preview limited: this Word document has unsupported archive paths.",
  "word-limited-auxiliary-markup":
    "Preview limited: this Word document has too much auxiliary markup.",
  "word-limited-expanded-markup":
    "Preview limited: this Word document has too much expanded markup.",
  "word-fonts-unprepared": "The document's fonts could not be prepared",
  "word-no-pages": "The document produced no pages",
  "workbook-cell-coordinates": "This workbook contains invalid cell coordinates.",
  "workbook-dimensions": "This workbook contains invalid worksheet dimensions.",
  "workbook-xml-nesting": "This workbook contains excessive XML nesting.",
  "workbook-structure": "This workbook contains invalid worksheet structure.",
  "workbook-row-coordinates": "This workbook contains invalid row coordinates.",
  "workbook-too-many-rows": "This workbook exceeds the preview limit: 250,000 rows.",
  "workbook-inconsistent-rows": "This workbook contains inconsistent cell rows.",
  "workbook-too-many-cells":
    "This workbook exceeds the preview limit: 2 million cells or 8 million grid positions.",
  "workbook-cell-metadata": "This workbook contains invalid cell metadata.",
  "workbook-no-data": "This workbook has no worksheet data.",
  "workbook-duplicate-styles": "This workbook contains duplicate stylesheet blocks.",
  "workbook-sheet-count": "This workbook has invalid or too many sheets.",
  "workbook-missing-sheet": "This workbook has a missing worksheet.",
  "office-too-large-expanded": "The expanded document is too large to preview safely.",
  "office-invalid": "This file is damaged or is not a valid Office document.",
  "office-too-many-entries": "This file contains too many archive entries to preview.",
  "office-not-open-xml": "This is not a valid Office Open XML file.",
  "office-timeout": "This document took too long to preview. Open it in another app.",
  "office-engine-stopped": "The Office engine stopped",
  "office-engine-unreadable": "The Office engine sent an unreadable reply",
  "presentation-no-worker-fonts": "This browser has no fonts in workers",
} as const;

export type PreviewFailureCode = keyof typeof PREVIEW_FAILURE_MESSAGES;

export function previewFailureText(failure: PreviewFailure): string {
  return failure.code ? PREVIEW_FAILURE_MESSAGES[failure.code] : failure.message;
}

export function previewErrorText(cause: unknown): string {
  if (isPreviewError(cause) || isZipError(cause)) return PREVIEW_FAILURE_MESSAGES[cause.code];
  return cause instanceof Error && cause.message ? cause.message : "Could not show this document.";
}
