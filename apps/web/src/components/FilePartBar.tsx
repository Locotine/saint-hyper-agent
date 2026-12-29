// FILE: FilePartBar.tsx
// Purpose: Pages through a file that is shown part by part, because it is large or not text.
// Layer: Web file-preview chrome
// Exports: FilePartBar

import type { ProjectReadFileResult } from "@saint/contracts";

import { ChevronLeftIcon, ChevronRightIcon } from "~/lib/icons";
import { FILE_SURFACE_SUBHEADER_CLASS, FileSurfaceAction } from "./office/officeChrome";
import { PdfPageIndicator } from "./pdf/PdfViewerToolbar";

function sizeLabel(bytes: number): string {
  const units = ["bytes", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${unit === 0 ? value : value.toFixed(1)} ${units[unit]}`;
}

export function FilePartBar(props: {
  part: NonNullable<ProjectReadFileResult["part"]>;
  loading: boolean;
  onSelect: (index: number) => void;
}) {
  const { index, count, size, binary } = props.part;
  return (
    <div className={FILE_SURFACE_SUBHEADER_CLASS} aria-busy={props.loading}>
      <span className="min-w-0 flex-1 truncate">
        {binary ? "Binary file, shown as hex" : "Large file, shown in parts"} · {sizeLabel(size)}
      </span>
      {count > 1 ? (
        <>
          <FileSurfaceAction
            label="Previous part"
            disabled={index === 0}
            onPress={() => props.onSelect(index - 1)}
          >
            <ChevronLeftIcon aria-hidden="true" className="size-4" />
          </FileSurfaceAction>
          <PdfPageIndicator
            key={index}
            currentPage={index + 1}
            numPages={count}
            onJumpToPage={(page) => props.onSelect(page - 1)}
          />
          <FileSurfaceAction
            label="Next part"
            disabled={index === count - 1}
            onPress={() => props.onSelect(index + 1)}
          >
            <ChevronRightIcon aria-hidden="true" className="size-4" />
          </FileSurfaceAction>
        </>
      ) : null}
    </div>
  );
}
