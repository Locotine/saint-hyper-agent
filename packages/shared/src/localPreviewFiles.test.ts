import { describe, expect, it } from "vitest";

import { isSupportedLocalPreviewFilePath, officePreviewKindOf } from "./localPreviewFiles";

describe("officePreviewKindOf", () => {
  it("tells Office documents apart by their extension", () => {
    expect(officePreviewKindOf("docs/Báo cáo.DOCX")).toBe("docx");
    expect(officePreviewKindOf("cu.doc")).toBe("docx");
    expect(officePreviewKindOf("C:\\so lieu\\q4.xlsm")).toBe("xlsx");
    expect(officePreviewKindOf("deck.ppsx")).toBe("pptx");
    for (const path of ["notes.md", "docx", "data.csv", "a.docx/readme"]) {
      expect(officePreviewKindOf(path)).toBeNull();
    }
  });

  it("serves them next to images, videos and PDFs", () => {
    for (const path of ["a.docx", "a.xls", "a.pptx", "a.pdf", "a.png", "a.mp4"]) {
      expect(isSupportedLocalPreviewFilePath(path)).toBe(true);
    }
    expect(isSupportedLocalPreviewFilePath("a.zip")).toBe(false);
  });
});
