// The world of a `browser_run` script: `page`, `human`, `snapshot`, and `overlays` around one
// host function that acts on the script's tab. The names follow Playwright, which is what
// agents already write. Evaluates to the function the host settles calls with.
(() => {
  const hostRpc = globalThis.__saintHostRpc;
  const hostLog = globalThis.__saintHostLog;
  delete globalThis.__saintHostRpc;
  delete globalThis.__saintHostLog;
  delete globalThis.SharedArrayBuffer;

  // `page.url()` answers at once, as in Playwright: the host tells the address with every answer.
  let pageUrl = globalThis.__saintPageUrl;
  delete globalThis.__saintPageUrl;

  const { parse, stringify } = JSON;
  const pending = Object.create(null);
  let nextId = 0;
  const host = (method, args = {}) =>
    new Promise((resolve, reject) => {
      const id = nextId++;
      pending[id] = { resolve, reject };
      hostRpc(id, "browser", "page", method, stringify(args));
    }).then((answer) => {
      if (answer.url) pageUrl = answer.url;
      return answer.value;
    });

  const text = (value) =>
    value instanceof RegExp ? { source: value.source, flags: value.flags } : String(value);
  const defined = (record) =>
    Object.fromEntries(Object.entries(record).filter(([, value]) => value !== undefined));
  const source = (fn) => (typeof fn === "function" ? `(${fn})` : null);

  // A selector string as lookup steps: `text=`, `xpath=`, `aria-ref=`, `css=`, and `>>` chains.
  const parseSelector = (selector) =>
    String(selector)
      .split(/\s*>>\s*/u)
      .map((part) => {
        if (part.startsWith("text=")) {
          const value = part.slice(5).trim();
          const quoted = /^(["'])(.*)\1$/u.exec(value);
          return { by: "text", value: quoted ? quoted[2] : value, exact: Boolean(quoted) };
        }
        if (part.startsWith("xpath=")) return { by: "xpath", value: part.slice(6) };
        if (part.startsWith("aria-ref=")) return { by: "ref", value: part.slice(9) };
        if (part.startsWith("nth=")) return { by: "nth", value: Number(part.slice(4)) };
        if (/^(\/\/|\.\.|\()/u.test(part)) return { by: "xpath", value: part };
        return { by: "css", value: part.startsWith("css=") ? part.slice(4) : part };
      });

  class Finder {
    constructor(steps) {
      Object.defineProperty(this, "steps", { value: steps });
    }
    #with(step) {
      return new Locator([...this.steps, ...[step].flat()]);
    }
    locator(selector, options) {
      const next = this.#with(
        selector instanceof Locator ? selector.steps : parseSelector(selector),
      );
      return options ? next.filter(options) : next;
    }
    getByRole(role, options = {}) {
      const { name, ...rest } = options;
      return this.#with(
        defined({ by: "role", role, name: name === undefined ? undefined : text(name), ...rest }),
      );
    }
    getByText(value, { exact } = {}) {
      return this.#with({ by: "text", value: text(value), exact });
    }
    getByLabel(value, { exact } = {}) {
      return this.#with({ by: "label", value: text(value), exact });
    }
    getByPlaceholder(value, { exact } = {}) {
      return this.#with({ by: "placeholder", value: text(value), exact });
    }
    getByAltText(value, { exact } = {}) {
      return this.#with({ by: "alt", value: text(value), exact });
    }
    getByTitle(value, { exact } = {}) {
      return this.#with({ by: "title", value: text(value), exact });
    }
    getByTestId(value) {
      return this.#with({ by: "data-testid", value: text(value), exact: true });
    }
    frameLocator(selector) {
      return this.#with([...parseSelector(selector), { by: "frame" }]);
    }
  }

  class Locator extends Finder {
    #read(name, input) {
      return host("read", { name, input: { steps: this.steps, ...input } });
    }
    #act(name, input = {}, { timeout, ...options } = {}) {
      return host(
        "act",
        defined({ name, timeout, input: { steps: this.steps, ...options, ...input } }),
      );
    }
    filter({ hasText, hasNotText, has, hasNot, visible } = {}) {
      return new Locator([
        ...this.steps,
        defined({
          by: "filter",
          hasText: hasText === undefined ? undefined : text(hasText),
          hasNotText: hasNotText === undefined ? undefined : text(hasNotText),
          has: has?.steps,
          hasNot: hasNot?.steps,
          visible,
        }),
      ]);
    }
    nth(value) {
      return new Locator([...this.steps, { by: "nth", value }]);
    }
    first() {
      return this.nth(0);
    }
    last() {
      return this.nth(-1);
    }
    or(other) {
      return new Locator([...this.steps, { by: "or", steps: other.steps }]);
    }
    and(other) {
      return new Locator([...this.steps, { by: "and", steps: other.steps }]);
    }
    contentFrame() {
      return new Locator([...this.steps, { by: "frame" }]);
    }
    async all() {
      return Array.from({ length: await this.count() }, (_, at) => this.nth(at));
    }
    count() {
      return this.#read("count");
    }
    textContent(options) {
      return host("act", { name: "text", input: { steps: this.steps }, ...options });
    }
    innerText(options) {
      return host("act", { name: "innerText", input: { steps: this.steps }, ...options });
    }
    innerHTML(options) {
      return host("act", { name: "html", input: { steps: this.steps }, ...options });
    }
    inputValue(options) {
      return host("act", { name: "value", input: { steps: this.steps }, ...options });
    }
    getAttribute(name, options) {
      return host("act", { name: "attribute", input: { steps: this.steps, name }, ...options });
    }
    allTextContents() {
      return this.#read("texts");
    }
    allInnerTexts() {
      return this.#read("texts", { inner: true });
    }
    boundingBox() {
      return this.#read("box");
    }
    isVisible() {
      return this.#read("visible");
    }
    async isHidden() {
      return !(await this.isVisible());
    }
    isEnabled() {
      return this.#read("enabled");
    }
    async isDisabled() {
      return !(await this.isEnabled());
    }
    isEditable() {
      return this.#read("editable");
    }
    isChecked() {
      return this.#read("checked");
    }
    click(options) {
      return this.#act("click", {}, options);
    }
    dblclick(options) {
      return this.#act("click", { clickCount: 2 }, options);
    }
    hover(options) {
      return this.#act("hover", {}, options);
    }
    tap(options) {
      return this.click(options);
    }
    fill(value, options) {
      return this.#act("fill", { text: String(value) }, options);
    }
    clear(options) {
      return this.fill("", options);
    }
    pressSequentially(value, options) {
      return this.#act("type", { text: String(value) }, options);
    }
    type(value, options) {
      return this.pressSequentially(value, options);
    }
    press(key, options) {
      return this.#act("press", { key }, options);
    }
    selectOption(values, options) {
      return this.#act("select", { values: [values].flat() }, options);
    }
    check(options) {
      return this.setChecked(true, options);
    }
    uncheck(options) {
      return this.setChecked(false, options);
    }
    setChecked(checked, options) {
      return this.#act("check", { checked: Boolean(checked) }, options);
    }
    focus(options) {
      return this.#act("focus", {}, options);
    }
    blur(options) {
      return this.#act("blur", {}, options);
    }
    selectText(options) {
      return this.#act("selectText", {}, options);
    }
    scrollIntoViewIfNeeded(options) {
      return this.#act("reveal", {}, options);
    }
    dragTo(target, options) {
      return this.#act("drag", { to: target.steps }, options);
    }
    dispatchEvent(type, _init, options) {
      return this.#act("dispatch", { type }, options);
    }
    waitFor({ state = "visible", timeout } = {}) {
      return this.#act("waitFor", { state }, { timeout });
    }
    evaluate(fn, argument) {
      return host("evaluate", { fn: callable(fn), argument, steps: this.steps });
    }
    evaluateAll(fn, argument) {
      return host("evaluate", { fn: callable(fn), argument, steps: this.steps, all: true });
    }
    toString() {
      return `locator(${stringify(this.steps)})`;
    }
  }

  const callable = (fn) => source(fn) ?? `(() => (${String(fn)}))`;
  // Playwright's URL patterns: `*` stays inside one path segment and `**` crosses them.
  const patternOf = (url) => {
    if (url instanceof RegExp) return text(url);
    if (typeof url !== "string")
      throw new TypeError("page.waitForURL takes a string, a glob, or a regular expression.");
    const parts = url.split(/(\*\*|\*)/u).map((part) => {
      if (part === "**") return ".*";
      if (part === "*") return "[^/]*";
      return part.replace(/[.+?^${}()|[\]\\]/gu, "\\$&");
    });
    return { source: `^${parts.join("")}$`, flags: "" };
  };
  const at = (x, y) => {
    if (!Number.isFinite(x) || !Number.isFinite(y)) throw new TypeError("x and y must be numbers.");
    return { x, y };
  };

  class Page extends Finder {
    url() {
      return pageUrl;
    }
    title() {
      return host("title");
    }
    content() {
      return host("read", { name: "content", input: {} });
    }
    goto(url, options) {
      return host("goto", { url: String(url), ...options });
    }
    reload(options) {
      return host("reload", options);
    }
    goBack(options) {
      return host("back", options);
    }
    goForward(options) {
      return host("forward", options);
    }
    waitForLoadState(state = "load", options) {
      return host("waitForLoadState", { state, ...options });
    }
    waitForURL(url, options) {
      return host("waitForURL", { url: patternOf(url), ...options });
    }
    waitForTimeout(ms) {
      return host("sleep", { ms: Number(ms) });
    }
    waitForSelector(selector, options) {
      return this.locator(selector).first().waitFor(options);
    }
    waitForFunction(fn, argument, options) {
      return host("waitForFunction", { fn: callable(fn), argument, ...options });
    }
    evaluate(fn, argument) {
      return host("evaluate", { fn: callable(fn), argument });
    }
    viewportSize() {
      return host("viewport");
    }
    $eval(selector, fn, argument) {
      return this.locator(selector).first().evaluate(fn, argument);
    }
    $$eval(selector, fn, argument) {
      return this.locator(selector).evaluateAll(fn, argument);
    }
  }
  for (const name of [
    "click",
    "dblclick",
    "hover",
    "fill",
    "type",
    "press",
    "check",
    "uncheck",
    "focus",
    "selectOption",
    "textContent",
    "innerText",
    "innerHTML",
    "inputValue",
    "getAttribute",
    "isVisible",
    "isHidden",
    "isEnabled",
    "isDisabled",
    "isChecked",
  ]) {
    Page.prototype[name] = function (selector, ...rest) {
      return this.locator(selector)[name](...rest);
    };
  }

  const page = new Page([]);
  let pointer = { x: 0, y: 0 };
  const input = (name, value) => host("act", { name, input: value });
  page.keyboard = Object.freeze({
    press: (key) => input("keyboard", { action: "press", text: String(key) }),
    type: (value) => input("keyboard", { action: "type", text: String(value) }),
    insertText: (value) => input("keyboard", { action: "insertText", text: String(value) }),
  });
  page.mouse = Object.freeze({
    move: (x, y) => {
      pointer = at(x, y);
      return input("mouse", { action: "move", point: pointer });
    },
    click: (x, y, options) => {
      pointer = at(x, y);
      return input("mouse", { ...options, action: "click", point: pointer });
    },
    dblclick: (x, y) => {
      pointer = at(x, y);
      return input("mouse", { action: "click", clickCount: 2, point: pointer });
    },
    down: () => input("mouse", { action: "down", point: pointer }),
    up: () => input("mouse", { action: "up", point: pointer }),
    wheel: (dx, dy) => input("scroll", { dx, dy, point: pointer }),
  });
  Object.freeze(page);

  const target = (value) => (value instanceof Locator ? value : page.locator(value));
  const human = Object.freeze({
    click: (where, options) => target(where).click(options),
    hover: (where, options) => target(where).hover(options),
    type: (where, value, options) => target(where).fill(value, options),
    press: (key) => page.keyboard.press(key),
    scroll: (first, second) => {
      const [where, by] =
        first instanceof Locator || typeof first === "string"
          ? [target(first), second]
          : [null, typeof second === "number" ? { x: first, y: second } : first];
      const { dx, dy, x = dx, y = dy } = typeof by === "number" ? { y: by } : (by ?? { y: 600 });
      if (x === undefined && y === undefined)
        throw new TypeError("human.scroll needs a distance, such as 600 or { y: 600 }");
      return input("scroll", { ...(where ? { steps: where.steps } : {}), dx: x ?? 0, dy: y ?? 0 });
    },
  });

  const overlays = Object.freeze({
    // Closes a dialog or cookie banner the way a reader would, preferring the refusal.
    async dismiss() {
      const boxes = page.locator(
        'dialog[open],[role="dialog"],[aria-modal="true"],[id*="cookie" i],[class*="cookie" i],[id*="consent" i]',
      );
      const closed = [];
      for (const name of [
        /^(reject|decline|refuse|deny)( all)?/iu,
        /^(only|use) (necessary|essential)/iu,
        /^(close|dismiss|not now|no,? thanks|skip|×|✕)$/iu,
      ]) {
        const button = boxes.getByRole("button", { name }).filter({ visible: true }).first();
        if ((await button.count()) && (await button.isVisible())) {
          closed.push(await button.innerText());
          await button.click({ timeout: 1000 });
        }
      }
      if (!closed.length) await page.keyboard.press("Escape");
      return { closed };
    },
  });

  const formatPart = (item) => {
    if (typeof item === "string") return item;
    try {
      return stringify(item) ?? String(item);
    } catch {
      return String(item);
    }
  };
  const logger =
    (level) =>
    (...parts) =>
      hostLog(level, parts.map(formatPart).join(" "));
  globalThis.console = Object.freeze({
    log: logger("log"),
    info: logger("info"),
    warn: logger("warn"),
    error: logger("error"),
    debug: logger("debug"),
  });
  Object.assign(globalThis, {
    page,
    human,
    overlays,
    snapshot: ({ within, locator, interactive, maxChars } = {}) => {
      const scope = within ?? locator;
      return host("read", {
        name: "snapshot",
        input: defined({
          interactive,
          maxChars,
          within: scope === undefined ? undefined : target(scope).steps,
        }),
      });
    },
  });
  globalThis.__saintApi = Object.freeze({});

  return (id, ok, payload) => {
    const call = pending[id];
    delete pending[id];
    if (!ok) call.reject(new Error(payload));
    else call.resolve(payload === undefined ? undefined : parse(payload));
  };
})();
