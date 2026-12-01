import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

// .reveal-btn is positioned absolutely: without its .api-key-field wrapper it
// leaves the input and floats at the edge of the page.
test("every key reveal button sits in the field of its own input", () => {
  const html = readFileSync(new URL("../src/views/main.html", import.meta.url), "utf8");
  const buttons = [...html.matchAll(/class="reveal-btn[^"]*" data-target="(\w+)"/g)];
  assert.ok(buttons.length > 0);
  for (const button of buttons) {
    const before = html.slice(0, button.index);
    const field = before.slice(before.lastIndexOf('<div class="api-key-field'));
    assert.ok(field.includes(`id="${button[1]}"`) && !field.includes("</div>"), button[1]);
  }
});
