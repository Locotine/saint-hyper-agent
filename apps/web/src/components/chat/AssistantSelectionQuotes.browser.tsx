import "../../index.css";

import { page } from "vitest/browser";
import { expect, it } from "vitest";
import { render } from "vitest-browser-react";

import { AssistantSelectionQuotes } from "./AssistantSelectionQuotes";

it("shows the quoted text, and a long one in full on click", async () => {
  const long = Array.from({ length: 12 }, (_, index) => `Line ${index + 1}`).join("\n");
  await render(
    <div className="flex w-80 flex-col">
      <AssistantSelectionQuotes
        selections={[
          { id: "a", text: "commit and push?" },
          { id: "b", text: long },
        ]}
      />
    </div>,
  );
  await expect.element(page.getByText("commit and push?")).toBeVisible();
  const quote = page.getByRole("button", { name: /Line 1/ });
  const height = quote.element().getBoundingClientRect().height;
  await quote.click();
  await expect.element(quote).toHaveAttribute("aria-expanded", "true");
  expect(quote.element().getBoundingClientRect().height).toBeGreaterThan(height * 2);
});
