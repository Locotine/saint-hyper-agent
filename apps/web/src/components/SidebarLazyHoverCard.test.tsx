import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";

import { LazySidebarPreviewCard, LazySidebarTooltip } from "./SidebarLazyHoverCard";

describe("SidebarLazyHoverCard", () => {
  it("does not invoke renderPopup while closed on initial render", () => {
    const renderTooltipPopup = vi.fn(() => <div>tooltip popup</div>);
    const renderPreviewPopup = vi.fn(() => <div>preview popup</div>);

    const tooltipHtml = renderToStaticMarkup(
      <LazySidebarTooltip renderPopup={renderTooltipPopup}>
        <span>trigger</span>
      </LazySidebarTooltip>,
    );
    const previewHtml = renderToStaticMarkup(
      <LazySidebarPreviewCard renderPopup={renderPreviewPopup}>
        <span>project trigger</span>
      </LazySidebarPreviewCard>,
    );

    expect(tooltipHtml).toContain("trigger");
    expect(tooltipHtml).not.toContain("tooltip popup");
    expect(renderTooltipPopup).not.toHaveBeenCalled();

    expect(previewHtml).toContain("project trigger");
    expect(previewHtml).not.toContain("preview popup");
    expect(renderPreviewPopup).not.toHaveBeenCalled();
  });
});
