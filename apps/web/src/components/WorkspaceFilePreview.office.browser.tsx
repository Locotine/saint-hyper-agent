// FILE: WorkspaceFilePreview.office.browser.tsx
// Purpose: Browser regressions for in-app Word and Excel previews.
// Layer: Focused component integration tests

import "../index.css";

import type { NativeApi } from "@saint/contracts";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import JSZip from "jszip";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

import { WorkspaceFilePreview } from "./WorkspaceFilePreview";

const XML = '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>';
const PACKAGE = "http://schemas.openxmlformats.org/package/2006";
const OFFICE = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const MIME = "application/vnd.openxmlformats-officedocument";

/** An Office file whose `main` part has `content`, next to `parts` it is related to. */
async function officeFile(input: {
  main: string;
  type: string;
  content: string;
  parts?: Record<string, { type: string; relation: string; content: string }>;
}): Promise<ArrayBuffer> {
  const zip = new JSZip();
  const [folder, name] = input.main.split("/") as [string, string];
  const parts = Object.entries(input.parts ?? {});
  const types = [[input.main, input.type], ...parts.map(([path, part]) => [path, part.type])];
  zip.file(
    "[Content_Types].xml",
    `${XML}<Types xmlns="${PACKAGE}/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/>${types
      .map(([path, type]) => `<Override PartName="/${path}" ContentType="${MIME}.${type}+xml"/>`)
      .join("")}</Types>`,
  );
  zip.file(
    "_rels/.rels",
    `${XML}<Relationships xmlns="${PACKAGE}/relationships"><Relationship Id="rId1" Type="${OFFICE}/officeDocument" Target="${input.main}"/></Relationships>`,
  );
  zip.file(
    `${folder}/_rels/${name}.rels`,
    `${XML}<Relationships xmlns="${PACKAGE}/relationships">${parts
      .map(
        ([path, part], index) =>
          `<Relationship Id="rId${index + 1}" Type="${OFFICE}/${part.relation}" Target="${path.slice(folder.length + 1)}"/>`,
      )
      .join("")}</Relationships>`,
  );
  zip.file(input.main, XML + input.content);
  for (const [path, part] of parts) zip.file(path, XML + part.content);
  return zip.generateAsync({ type: "arraybuffer" });
}

const wordFile = () =>
  officeFile({
    main: "word/document.xml",
    type: "wordprocessingml.document.main",
    content:
      '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Báo cáo quý</w:t></w:r></w:p><w:sectPr><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440" w:header="720" w:footer="720" w:gutter="0"/></w:sectPr></w:body></w:document>',
  });

const SHEET = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const spreadsheetFile = () =>
  officeFile({
    main: "xl/workbook.xml",
    type: "spreadsheetml.sheet.main",
    content: `<workbook xmlns="${SHEET}" xmlns:r="${OFFICE}"><sheets><sheet name="Doanh thu" sheetId="1" r:id="rId1"/></sheets></workbook>`,
    parts: {
      "xl/worksheets/sheet1.xml": {
        type: "spreadsheetml.worksheet",
        relation: "worksheet",
        content: `<worksheet xmlns="${SHEET}"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Tháng</t></is></c><c r="B1"><v>1250</v></c></row></sheetData></worksheet>`,
      },
    },
  });

const readFile = vi.fn();
const originalFetch = window.fetch;

beforeEach(() => {
  readFile.mockReset();
  Object.defineProperty(window, "nativeApi", {
    configurable: true,
    value: { projects: { readFile } } as unknown as NativeApi,
  });
});

afterEach(() => {
  window.fetch = originalFetch;
  Reflect.deleteProperty(window, "nativeApi");
  document.body.innerHTML = "";
});

async function openPreview(filePath: string, contents: ArrayBuffer) {
  const requested: string[] = [];
  window.fetch = async (input, init) => {
    const url = input instanceof Request ? input.url : String(input);
    if (!url.includes("/api/local-image")) return originalFetch(input, init);
    requested.push(url);
    return new Response(contents.slice(0));
  };
  await render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <div style={{ display: "flex", width: 900, height: 700 }}>
        <WorkspaceFilePreview workspaceRoot="/repo" filePath={filePath} />
      </div>
    </QueryClientProvider>,
  );
  return requested;
}

const SLOW = { timeout: 60_000 };

it("draws the pages of a Word document without reading it as text", async () => {
  const requested = await openPreview("docs/bao-cao.docx", await wordFile());
  await expect.element(page.getByText("1 page", { exact: true }), SLOW).toBeVisible();
  await vi.waitFor(() => expect(document.querySelector("canvas")).not.toBeNull(), SLOW);
  expect(requested[0]).toContain("path=docs%2Fbao-cao.docx");
  expect(readFile).not.toHaveBeenCalled();
});

it("draws the sheets of a workbook without reading it as text", async () => {
  await openPreview("so-lieu.xlsx", await spreadsheetFile());
  await expect.element(page.getByText("Doanh thu", { exact: true }), SLOW).toBeVisible();
  await vi.waitFor(() => expect(document.querySelector("canvas")).not.toBeNull(), SLOW);
  expect(readFile).not.toHaveBeenCalled();
});

it("says why a damaged document cannot be shown", async () => {
  await openPreview("hong.docx", new TextEncoder().encode("not a document").buffer);
  await expect
    .element(page.getByRole("alert"), SLOW)
    .toHaveTextContent("This file is damaged or is not a valid Office document.");
  expect(readFile).not.toHaveBeenCalled();
});

it("shows an older document as the PDF its host makes, or why it cannot", async () => {
  const requested: string[] = [];
  globalThis.fetch = async (input, init) => {
    const url = input instanceof Request ? input.url : String(input);
    if (!url.includes("/api/local-image")) return originalFetch(input, init);
    requested.push(url);
    return Response.json({ error: "Install LibreOffice on this computer." }, { status: 501 });
  };
  await render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <WorkspaceFilePreview workspaceRoot="/repo" filePath="cu.doc" />
    </QueryClientProvider>,
  );
  await expect.element(page.getByText("Install LibreOffice on this computer.")).toBeVisible();
  expect(requested[0]).toContain("as=pdf");
  expect(readFile).not.toHaveBeenCalled();
});
