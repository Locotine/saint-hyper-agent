// Runs in the main frame of every page the in-app browser opens, before the page's own
// scripts. It records console and network activity, answers dialogs while an agent acts, and
// holds the element lookup and input actions `browser_run` uses. Everything it returns comes
// from the page and is untrusted.
(() => {
  if (window !== window.top || Object.hasOwn(window, "__saintBrowser")) return;

  // ── diagnostics ────────────────────────────────────────────────────────────
  const MAX_LOGS = 400;
  let logs = [];
  let dropped = 0;
  let inflight = 0;
  let lastNetworkAt = Date.now();
  let requestSerial = 0;
  const documentKey = Math.random().toString(36).slice(2, 10);
  const cut = (text, max) => (text.length > max ? text.slice(0, max) : text);
  const push = (entry) => {
    if (logs.length >= MAX_LOGS) {
      logs.shift();
      dropped += 1;
    }
    logs.push({ ...entry, timestamp: new Date().toISOString() });
  };
  const describe = (value) => {
    if (typeof value === "string") return value;
    if (value instanceof Error) return value.stack || `${value.name}: ${value.message}`;
    if (value instanceof Element) return `<${value.localName}>`;
    try {
      return JSON.stringify(value) ?? String(value);
    } catch {
      return String(value);
    }
  };
  for (const level of ["debug", "info", "log", "warn", "error"]) {
    const original = console[level];
    console[level] = function (...parts) {
      // A page's own rules can make the app's bridge change its way; the page did not say this.
      if (typeof parts[0] === "string" && parts[0].startsWith("IPC custom protocol failed")) return;
      try {
        push({ kind: "console", level, text: cut(parts.map(describe).join(" "), 1000) });
      } catch {}
      return original.apply(this, parts);
    };
  }
  addEventListener(
    "error",
    (event) => {
      if (event.target && event.target !== window) {
        const url = event.target.src || event.target.href;
        if (url)
          network("failure", nextRequest(), String(url), "GET", { errorText: "Load failed" });
        return;
      }
      push({
        kind: "console",
        level: "exception",
        text: cut(event.error ? describe(event.error) : String(event.message), 1000),
        url: event.filename || undefined,
        lineNumber: event.lineno || undefined,
        columnNumber: event.colno || undefined,
      });
    },
    true,
  );
  addEventListener("unhandledrejection", (event) => {
    // The app's own notification script runs in every web view and is refused in a tab. That is
    // not the page's error.
    const refused = /notification[.|]is_perm/u;
    if (typeof event.reason === "string" && refused.test(event.reason)) {
      event.preventDefault();
      return;
    }
    push({
      kind: "console",
      level: "exception",
      text: cut(`Unhandled rejection: ${describe(event.reason)}`, 1000),
    });
  });
  const nextRequest = () => `${documentKey}-${(requestSerial += 1)}`;
  const absolute = (url) => {
    try {
      return cut(new URL(url, document.baseURI).href, 2000);
    } catch {
      return cut(String(url), 2000);
    }
  };
  const network = (phase, requestId, url, method, more) => {
    lastNetworkAt = Date.now();
    push({ kind: "network", phase, requestId, url: absolute(url), method, ...more });
  };
  const mimeOf = (type) => (type ? cut(type.split(";")[0].trim(), 200) : undefined);
  const statusOf = (status) => (status >= 100 && status <= 599 ? status : undefined);
  const originalFetch = window.fetch;
  if (originalFetch) {
    window.fetch = function (input, init) {
      const id = nextRequest();
      const url = input instanceof Request ? input.url : String(input);
      const method = cut(
        String(init?.method ?? (input instanceof Request ? input.method : "GET")).toUpperCase(),
        32,
      );
      const started = performance.now();
      inflight += 1;
      network("request", id, url, method);
      return originalFetch.apply(this, arguments).then(
        (response) => {
          inflight -= 1;
          network("response", id, response.url || url, method, {
            status: statusOf(response.status),
            mimeType: mimeOf(response.headers.get("content-type")),
            durationMs: performance.now() - started,
          });
          return response;
        },
        (error) => {
          inflight -= 1;
          network("failure", id, url, method, {
            errorText: cut(String(error?.message ?? error), 500),
            durationMs: performance.now() - started,
          });
          throw error;
        },
      );
    };
  }
  const xhr = XMLHttpRequest.prototype;
  const requests = new WeakMap();
  const originalOpen = xhr.open;
  const originalSend = xhr.send;
  xhr.open = function (method, url) {
    requests.set(this, { method: cut(String(method).toUpperCase(), 32), url: String(url) });
    return originalOpen.apply(this, arguments);
  };
  xhr.send = function () {
    const request = requests.get(this);
    if (request) {
      const id = nextRequest();
      const started = performance.now();
      inflight += 1;
      network("request", id, request.url, request.method);
      this.addEventListener("loadend", () => {
        inflight -= 1;
        const durationMs = performance.now() - started;
        if (this.status === 0) {
          network("failure", id, request.url, request.method, {
            errorText: "Request failed",
            durationMs,
          });
        } else {
          network("response", id, this.responseURL || request.url, request.method, {
            status: statusOf(this.status),
            mimeType: mimeOf(this.getResponseHeader("content-type")),
            durationMs,
          });
        }
      });
    }
    return originalSend.apply(this, arguments);
  };
  try {
    // The document and its images, scripts, and styles.
    new PerformanceObserver((list) => {
      for (const entry of list.getEntries()) {
        if (entry.initiatorType === "fetch" || entry.initiatorType === "xmlhttprequest") continue;
        network("response", nextRequest(), entry.name, "GET", {
          status: statusOf(entry.responseStatus ?? 0),
          durationMs: Math.max(0, entry.duration),
        });
      }
    }).observe({ entryTypes: ["navigation", "resource"] });
  } catch {}

  // ── dialogs ────────────────────────────────────────────────────────────────
  // A native dialog stops the page, so while an agent acts the page gets the answer a closed
  // dialog gives, and the agent is told about it.
  let dialogs = [];
  let agentUntil = 0;
  // The app's own dialog script replaced the page's functions with calls that are refused in a
  // tab, so that `confirm` gave a truthy promise. A fresh frame still has the browser's.
  const ask = (kind, args) => {
    const frame = document.createElement("iframe");
    frame.style.display = "none";
    document.documentElement.append(frame);
    try {
      return frame.contentWindow[kind](...args);
    } finally {
      frame.remove();
    }
  };
  const answer = (kind, action, value) =>
    function (message = "", preset) {
      if (Date.now() > agentUntil) return ask(kind, arguments);
      if (dialogs.length < 20) {
        dialogs.push({
          kind,
          message: cut(String(message), 1000),
          ...(preset === undefined ? {} : { defaultPrompt: cut(String(preset), 1000) }),
          action,
          openedAt: new Date().toISOString(),
        });
      }
      return value;
    };
  window.alert = answer("alert", "accepted", undefined);
  window.confirm = answer("confirm", "dismissed", false);
  window.prompt = answer("prompt", "dismissed", null);

  // `beforeunload` says a navigation began, before its document arrives.
  let leavingAt = 0;
  addEventListener("beforeunload", () => {
    leavingAt = Date.now();
  });

  // ── roles and names ────────────────────────────────────────────────────────
  const INPUT_ROLES = {
    button: "button",
    submit: "button",
    reset: "button",
    image: "button",
    checkbox: "checkbox",
    radio: "radio",
    range: "slider",
    number: "spinbutton",
    search: "searchbox",
  };
  const TAG_ROLES = {
    a: (el) => (el.hasAttribute("href") ? "link" : null),
    area: (el) => (el.hasAttribute("href") ? "link" : null),
    article: "article",
    aside: "complementary",
    button: "button",
    datalist: "listbox",
    dd: "definition",
    details: "group",
    dialog: "dialog",
    dt: "term",
    fieldset: "group",
    figure: "figure",
    footer: (el) => (el.closest("article,aside,main,nav,section") ? null : "contentinfo"),
    form: (el) => (hasOwnLabel(el) ? "form" : null),
    h1: "heading",
    h2: "heading",
    h3: "heading",
    h4: "heading",
    h5: "heading",
    h6: "heading",
    header: (el) => (el.closest("article,aside,main,nav,section") ? null : "banner"),
    hr: "separator",
    iframe: "iframe",
    img: (el) => (el.getAttribute("alt") === "" ? "presentation" : "img"),
    input: (el) => {
      const type = (el.getAttribute("type") || "text").toLowerCase();
      if (type === "hidden") return null;
      if (["text", "email", "tel", "url"].includes(type) && el.hasAttribute("list"))
        return "combobox";
      return INPUT_ROLES[type] ?? "textbox";
    },
    li: "listitem",
    main: "main",
    math: "math",
    menu: "list",
    meter: "meter",
    nav: "navigation",
    ol: "list",
    optgroup: "group",
    option: "option",
    output: "status",
    p: "paragraph",
    progress: "progressbar",
    search: "search",
    section: (el) => (hasOwnLabel(el) ? "region" : null),
    select: (el) => (el.multiple || el.size > 1 ? "listbox" : "combobox"),
    summary: "button",
    svg: (el) => (hasOwnLabel(el) ? "img" : null),
    table: "table",
    tbody: "rowgroup",
    td: "cell",
    textarea: "textbox",
    tfoot: "rowgroup",
    th: (el) => (el.getAttribute("scope") === "row" ? "rowheader" : "columnheader"),
    thead: "rowgroup",
    tr: "row",
    ul: "list",
  };
  const NAMED_BY_CONTENT = new Set(
    "button cell checkbox columnheader gridcell heading link menuitem menuitemcheckbox menuitemradio option radio row rowheader switch tab tooltip treeitem".split(
      " ",
    ),
  );
  const INTERACTIVE = new Set(
    "button checkbox combobox link listbox menuitem menuitemcheckbox menuitemradio option radio searchbox slider spinbutton switch tab textbox treeitem".split(
      " ",
    ),
  );
  const squash = (text) =>
    String(text ?? "")
      .replace(/\s+/gu, " ")
      .trim();
  const hasOwnLabel = (el) => el.hasAttribute("aria-label") || el.hasAttribute("aria-labelledby");
  const isElement = (node) => node?.nodeType === 1;
  const roleOf = (el) => {
    const explicit = squash(el.getAttribute("role")).split(" ")[0];
    if (explicit) return explicit === "none" ? "presentation" : explicit.toLowerCase();
    const rule = TAG_ROLES[el.localName];
    const role = typeof rule === "function" ? rule(el) : rule;
    if (role) return role;
    return el.isContentEditable && !el.parentElement?.isContentEditable ? "textbox" : null;
  };
  const styleOf = (el) => el.ownerDocument.defaultView.getComputedStyle(el);
  const isRendered = (el) => {
    if (el.checkVisibility) return el.checkVisibility({ visibilityProperty: true });
    return el.getClientRects().length > 0 && styleOf(el).visibility === "visible";
  };
  const isVisible = (el) => {
    if (!el.isConnected || !isRendered(el)) return false;
    const box = el.getBoundingClientRect();
    return box.width > 0 && box.height > 0;
  };
  const childrenOf = (node) => {
    if (node.localName === "slot" && node.assignedNodes) {
      const assigned = node.assignedNodes({ flatten: true });
      if (assigned.length) return assigned;
    }
    return [...(node.shadowRoot ?? node).childNodes];
  };
  const textOf = (node, depth = 0) => {
    if (node.nodeType === 3) return node.data;
    if (!isElement(node) || depth > 60) return "";
    if (["script", "style", "noscript", "template"].includes(node.localName)) return "";
    if (node.getAttribute("aria-hidden") === "true") return "";
    if (depth && !isRendered(node) && styleOf(node).display !== "contents") return "";
    const own = depth ? squash(node.getAttribute("aria-label")) : "";
    if (own) return ` ${own} `;
    if (node.localName === "img") return ` ${node.alt} `;
    if (node.localName === "input" && ["button", "submit", "reset"].includes(node.type))
      return ` ${node.value} `;
    const inner = childrenOf(node)
      .map((child) => textOf(child, depth + 1))
      .join("");
    return styleOf(node).display.startsWith("inline") ? inner : ` ${inner} `;
  };
  const byIds = (el, attribute) =>
    squash(el.getAttribute(attribute))
      .split(" ")
      .map((id) => id && el.getRootNode().getElementById?.(id))
      .filter(Boolean);
  const nameOf = (el) => {
    const labelled = byIds(el, "aria-labelledby");
    if (labelled.length) return squash(labelled.map((label) => textOf(label)).join(" "));
    const label = squash(el.getAttribute("aria-label"));
    if (label) return label;
    if (el.labels?.length) {
      const text = squash([...el.labels].map((item) => textOf(item)).join(" "));
      if (text) return text;
    }
    if (el.localName === "img" || el.localName === "area") return squash(el.alt || el.title);
    if (el.localName === "input") {
      if (["submit", "reset", "button"].includes(el.type))
        return (
          squash(el.value) || { submit: "Submit", reset: "Reset" }[el.type] || squash(el.title)
        );
      if (el.type === "image") return squash(el.alt || el.title || "Submit");
    }
    if (el.localName === "fieldset")
      return squash(
        textOf(el.querySelector(":scope > legend") ?? el.ownerDocument.createTextNode("")),
      );
    if (el.localName === "table" && el.caption) return squash(textOf(el.caption));
    if (el.localName === "svg") return squash(el.querySelector(":scope > title")?.textContent);
    if (NAMED_BY_CONTENT.has(roleOf(el))) {
      const text = squash(textOf(el));
      if (text) return text;
    }
    return squash(el.getAttribute("title") || el.getAttribute("placeholder"));
  };
  const isEnabled = (el) =>
    !el.matches(":disabled") && !el.closest('[aria-disabled="true"]') && !el.closest("[inert]");
  const isEditable = (el) =>
    el.isContentEditable ||
    ((el.localName === "textarea" || el.localName === "select" || isTextInput(el)) && !el.readOnly);
  const NOT_TEXT = new Set("button checkbox file hidden image radio reset submit".split(" "));
  const isTextInput = (el) => el.localName === "input" && !NOT_TEXT.has(el.type);
  const checkedOf = (el) => {
    if ("checked" in el) return el.checked;
    const state = el.getAttribute("aria-checked") ?? el.getAttribute("aria-pressed");
    return state === "true";
  };

  // ── element lookup ─────────────────────────────────────────────────────────
  class Failure extends Error {
    constructor(code, detail) {
      super(detail ? `${code}: ${detail}` : code);
      this.code = code;
    }
  }
  const matcher = (value, exact) => {
    if (value && typeof value === "object") {
      const pattern = new RegExp(value.source, value.flags.replace(/[gy]/gu, ""));
      return (text) => pattern.test(text);
    }
    const wanted = squash(value);
    if (exact) return (text) => squash(text) === wanted;
    return (text) => squash(text).toLowerCase().includes(wanted.toLowerCase());
  };
  const descend = (root, visit) => {
    const stack = [...(root.shadowRoot ?? root).children].reverse();
    while (stack.length) {
      const el = stack.pop();
      visit(el);
      const inner = el.shadowRoot ? [...el.children, ...el.shadowRoot.children] : [...el.children];
      for (let i = inner.length - 1; i >= 0; i -= 1) stack.push(inner[i]);
    }
  };
  const everyElement = (root, keep) => {
    const found = [];
    descend(root, (el) => keep(el) && found.push(el));
    return found;
  };
  // `:has-text("…")` and `:visible` are not CSS; they filter what the CSS before them finds.
  const queryCss = (root, selector) => {
    const filters = [];
    let css = selector.trim();
    for (;;) {
      const text = /:(has-text|text|text-is)\(\s*(["'])((?:(?!\2).)*)\2\s*\)$/u.exec(css);
      if (text) {
        const test = matcher(text[3], text[1] === "text-is");
        filters.push((el) => test(textOf(el)));
        css = css.slice(0, text.index);
      } else if (css.endsWith(":visible")) {
        filters.push(isVisible);
        css = css.slice(0, -":visible".length);
      } else break;
    }
    css = css.trim() || "*";
    let found;
    try {
      found = [...root.querySelectorAll(css)];
      if (!found.length || root.shadowRoot) {
        // Open shadow roots are searched when the plain query finds nothing.
        found = everyElement(root, (el) => el.matches(css));
      }
    } catch {
      throw new Failure("BrowserInvalidLocator");
    }
    return found.filter((el) => filters.every((test) => test(el)));
  };
  const queryXpath = (root, expression) => {
    const doc = root.ownerDocument ?? root;
    try {
      const found = doc.evaluate(
        expression.startsWith("/") && root !== doc ? `.${expression}` : expression,
        root,
        null,
        XPathResult.ORDERED_NODE_SNAPSHOT_TYPE,
        null,
      );
      return Array.from({ length: found.snapshotLength }, (_, i) => found.snapshotItem(i)).filter(
        isElement,
      );
    } catch {
      throw new Failure("BrowserInvalidLocator");
    }
  };
  const queryText = (root, value, exact) => {
    const test = matcher(value, exact);
    const found = everyElement(
      root,
      (el) =>
        !["script", "style", "noscript", "head", "title"].includes(el.localName) &&
        test(textOf(el)),
    );
    // The innermost element with the text, not every ancestor of it.
    const matched = new Set(found);
    return found.filter((el) => {
      let inner = false;
      descend(el, (child) => (inner ||= matched.has(child)));
      return !inner;
    });
  };
  const queryRole = (root, step) => {
    const name = step.name === undefined ? null : matcher(step.name, step.exact);
    return everyElement(root, (el) => {
      if (roleOf(el) !== step.role) return false;
      if (!step.includeHidden && !(isRendered(el) && !el.closest('[aria-hidden="true"]')))
        return false;
      if (step.checked !== undefined && checkedOf(el) !== step.checked) return false;
      if (step.disabled !== undefined && isEnabled(el) === step.disabled) return false;
      if (step.expanded !== undefined && el.getAttribute("aria-expanded") !== String(step.expanded))
        return false;
      if (
        step.selected !== undefined &&
        (el.selected ?? el.getAttribute("aria-selected") === "true") !== step.selected
      )
        return false;
      if (step.level !== undefined) {
        const level = el.getAttribute("aria-level") ?? /^h([1-6])$/u.exec(el.localName)?.[1];
        if (Number(level) !== step.level) return false;
      }
      return !name || name(nameOf(el));
    });
  };
  const queryLabel = (root, value, exact) => {
    const test = matcher(value, exact);
    return everyElement(root, (el) => {
      const byControl = [...(el.labels ?? [])].some((label) => test(textOf(label)));
      if (byControl || test(el.getAttribute("aria-label") ?? "\u0000")) return true;
      return byIds(el, "aria-labelledby").some((label) => test(textOf(label)));
    });
  };
  const queryAttribute = (root, attribute, value, exact) => {
    const test = matcher(value, exact);
    return everyElement(
      root,
      (el) => el.hasAttribute(attribute) && test(el.getAttribute(attribute)),
    );
  };
  let refs = new Map();
  const queryStep = (root, step) => {
    switch (step.by) {
      case "css":
        return queryCss(root, step.value);
      case "xpath":
        return queryXpath(root, step.value);
      case "role":
        return queryRole(root, step);
      case "text":
        return queryText(root, step.value, step.exact);
      case "label":
        return queryLabel(root, step.value, step.exact);
      case "placeholder":
      case "alt":
      case "title":
      case "data-testid":
        return queryAttribute(root, step.by, step.value, step.exact);
      case "ref": {
        const el = refs.get(step.value);
        if (!el?.isConnected) throw new Failure("BrowserStaleReference");
        return [el];
      }
      default:
        throw new Failure("BrowserInvalidLocator");
    }
  };
  const find = (steps, root = document) => {
    let found = [root];
    for (const step of steps) {
      if (step.by === "nth") {
        const at = step.value < 0 ? found.length + step.value : step.value;
        found = found[at] ? [found[at]] : [];
      } else if (step.by === "filter") {
        const has = step.hasText === undefined ? null : matcher(step.hasText);
        const hasNot = step.hasNotText === undefined ? null : matcher(step.hasNotText);
        found = found.filter(
          (el) =>
            (!has || has(textOf(el))) &&
            (!hasNot || !hasNot(textOf(el))) &&
            (!step.has || find(step.has, el).length > 0) &&
            (!step.hasNot || find(step.hasNot, el).length === 0) &&
            (step.visible === undefined || isVisible(el) === step.visible),
        );
      } else if (step.by === "or") {
        found = inOrder([...found, ...find(step.steps)]);
      } else if (step.by === "and") {
        const other = new Set(find(step.steps));
        found = found.filter((el) => other.has(el));
      } else if (step.by === "frame") {
        found = found.map((el) => {
          let doc = null;
          try {
            doc = el.contentDocument;
          } catch {}
          // The document of a frame from another site is out of reach.
          if (!doc) throw new Failure("BrowserInputUnsupported");
          return doc;
        });
      } else {
        found = inOrder(found.flatMap((from) => queryStep(from, step)));
      }
    }
    return found.filter(isElement);
  };
  const inOrder = (found) => {
    const unique = [...new Set(found)];
    if (unique.length < 2) return unique;
    return unique.sort((a, b) =>
      a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1,
    );
  };
  const one = (steps) => {
    const found = find(steps);
    if (!found.length) throw new Failure("BrowserTargetNotFound");
    if (found.length > 1) throw new Failure("BrowserTargetAmbiguous", `${found.length} matches`);
    return found[0];
  };

  // ── input ──────────────────────────────────────────────────────────────────
  const viewOf = (el) => el.ownerDocument.defaultView;
  const centerOf = (el, position) => {
    const boxes = [...el.getClientRects()].filter((box) => box.width > 0 && box.height > 0);
    const box = boxes[0] ?? el.getBoundingClientRect();
    return position
      ? { x: box.left + position.x, y: box.top + position.y }
      : { x: box.left + box.width / 2, y: box.top + box.height / 2 };
  };
  const deepest = (doc, x, y) => {
    let el = doc.elementFromPoint(x, y);
    while (el?.shadowRoot) {
      const inner = el.shadowRoot.elementFromPoint(x, y);
      if (!inner || inner === el) break;
      el = inner;
    }
    return el;
  };
  const composedContains = (outer, inner) => {
    for (let node = inner; node; node = node.parentNode ?? node.host)
      if (node === outer) return true;
    return false;
  };
  const ready = (steps, { force, position, editable } = {}) => {
    const el = one(steps);
    if (force) return { el, point: centerOf(el, position) };
    if (!isVisible(el)) throw new Failure("BrowserTargetNotVisible");
    if (!isEnabled(el)) throw new Failure("BrowserTargetNotEnabled");
    if (editable && !isEditable(el)) throw new Failure("BrowserTargetNotEditable");
    el.scrollIntoView({ block: "nearest", inline: "nearest", behavior: "instant" });
    let point = centerOf(el, position);
    const outside = () =>
      point.x < 0 ||
      point.y < 0 ||
      point.x >= viewOf(el).innerWidth ||
      point.y >= viewOf(el).innerHeight;
    if (outside()) {
      el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
      point = centerOf(el, position);
    }
    const hit = deepest(el.ownerDocument, point.x, point.y);
    const label = hit?.closest?.("label");
    if (hit && !composedContains(el, hit) && !composedContains(hit, el) && label?.control !== el)
      throw new Failure("BrowserTargetObscured");
    return { el, point };
  };
  const mouse = (type, el, point, more = {}) => {
    const View = viewOf(el);
    const Kind = type.startsWith("pointer") ? View.PointerEvent : View.MouseEvent;
    const quiet = type.endsWith("enter") || type.endsWith("leave");
    return el.dispatchEvent(
      new Kind(type, {
        bubbles: !quiet,
        cancelable: !quiet,
        composed: true,
        view: View,
        clientX: point.x,
        clientY: point.y,
        ...(type.startsWith("pointer")
          ? { pointerId: 1, pointerType: "mouse", isPrimary: true }
          : {}),
        ...more,
      }),
    );
  };
  const modifiersOf = (names = []) => ({
    altKey: names.includes("Alt"),
    ctrlKey: names.includes("Control") || names.includes("ControlOrMeta"),
    metaKey: names.includes("Meta"),
    shiftKey: names.includes("Shift"),
  });
  let hovered = null;
  const moveTo = (el, point, more) => {
    const target = deepest(el.ownerDocument, point.x, point.y) ?? el;
    const over = composedContains(el, target) ? target : el;
    if (hovered?.isConnected && hovered !== over) {
      mouse("pointerout", hovered, point, more);
      mouse("mouseout", hovered, point, more);
      mouse("mouseleave", hovered, point, more);
    }
    if (hovered !== over) {
      for (const type of ["pointerover", "pointerenter", "mouseover", "mouseenter"])
        mouse(type, over, point, more);
      hovered = over;
    }
    mouse("pointermove", over, point, more);
    mouse("mousemove", over, point, more);
    return over;
  };
  const focusOn = (el) => {
    const target = el.closest(
      'a[href],button,input,select,textarea,summary,[tabindex],[contenteditable=""],[contenteditable="true"]',
    );
    if (target) target.focus({ preventScroll: true });
    else el.ownerDocument.activeElement?.blur?.();
  };
  const BUTTONS = { left: 0, middle: 1, right: 2 };
  const clickAt = (el, point, { button = "left", clickCount = 1, modifiers } = {}) => {
    const held = modifiersOf(modifiers);
    const code = BUTTONS[button] ?? 0;
    const over = moveTo(el, point, held);
    for (let detail = 1; detail <= clickCount; detail += 1) {
      const pressed = { ...held, button: code, buttons: [1, 4, 2][code], detail };
      mouse("pointerdown", over, point, pressed);
      if (mouse("mousedown", over, point, pressed)) focusOn(over);
      const released = { ...held, button: code, buttons: 0, detail };
      mouse("pointerup", over, point, released);
      mouse("mouseup", over, point, released);
      if (!over.isConnected) return;
      if (code === 2) mouse("contextmenu", over, point, released);
      else mouse(code ? "auxclick" : "click", over, point, released);
    }
    if (clickCount > 1 && over.isConnected) mouse("dblclick", over, point, { ...held, detail: 2 });
  };
  const setNative = (el, value) => {
    const proto = Object.getPrototypeOf(el);
    const setter = Object.getOwnPropertyDescriptor(proto, "value")?.set;
    if (setter) setter.call(el, value);
    else el.value = value;
  };
  const changed = (el, type = "input", more = {}) =>
    el.dispatchEvent(
      type === "input"
        ? new (viewOf(el).InputEvent)("input", { bubbles: true, composed: true, ...more })
        : new (viewOf(el).Event)(type, { bubbles: true }),
    );
  const TYPED_ONLY = new Set("color date datetime-local month number range time week".split(" "));
  const insertText = (el, text) => {
    const doc = el.ownerDocument;
    if (!TYPED_ONLY.has(el.type) && doc.execCommand("insertText", false, text)) return;
    if (!("value" in el)) throw new Failure("BrowserTargetNotEditable");
    setNative(el, TYPED_ONLY.has(el.type) ? el.value + text : el.value + text);
    changed(el, "input", { data: text, inputType: "insertText" });
  };
  const fill = (el, text) => {
    el.focus({ preventScroll: true });
    if (el.localName === "select") return select(el, [text]);
    if ("value" in el) {
      if (TYPED_ONLY.has(el.type)) {
        setNative(el, text);
        if (el.value !== text && text !== "") throw new Failure("BrowserInvalidArguments");
        changed(el, "input", { data: text, inputType: "insertText" });
        return changed(el, "change");
      }
      el.select?.();
    } else {
      viewOf(el).getSelection().selectAllChildren(el);
    }
    const doc = el.ownerDocument;
    if (text === "") doc.execCommand("delete");
    else doc.execCommand("insertText", false, text);
    // A page may refuse the edit command; the value is then set the way frameworks watch.
    if ("value" in el && squash(el.value) !== squash(text)) {
      setNative(el, text);
      changed(el, "input", { data: text, inputType: "insertText" });
    }
    if ("value" in el) changed(el, "change");
  };
  const select = (el, values) => {
    if (el.localName !== "select") throw new Failure("BrowserTargetNotEditable");
    const wanted = values.map((value) => (typeof value === "object" ? value : { any: value }));
    const chosen = wanted.map((want) => {
      const found = [...el.options].find((option, index) =>
        want.any !== undefined
          ? option.value === want.any || squash(option.label) === squash(want.any)
          : (want.value === undefined || option.value === want.value) &&
            (want.label === undefined || squash(option.label) === squash(want.label)) &&
            (want.index === undefined || index === want.index),
      );
      if (!found) throw new Failure("BrowserTargetNotFound", "no such option");
      return found;
    });
    if (!el.multiple && chosen.length > 1) throw new Failure("BrowserInvalidArguments");
    for (const option of el.options) option.selected = chosen.includes(option);
    changed(el);
    changed(el, "change");
    return [...el.selectedOptions].map((option) => option.value);
  };

  const KEY_CODES = {
    Backspace: 8,
    Tab: 9,
    Enter: 13,
    Escape: 27,
    " ": 32,
    PageUp: 33,
    PageDown: 34,
    End: 35,
    Home: 36,
    ArrowLeft: 37,
    ArrowUp: 38,
    ArrowRight: 39,
    ArrowDown: 40,
    Delete: 46,
  };
  const codeOf = (key) => {
    if (/^[a-z]$/iu.test(key)) return `Key${key.toUpperCase()}`;
    if (/^\d$/u.test(key)) return `Digit${key}`;
    return key === " " ? "Space" : key;
  };
  const activeElement = () => {
    let el = document.activeElement ?? document.body;
    for (;;) {
      if (el.shadowRoot?.activeElement) el = el.shadowRoot.activeElement;
      else {
        let inner = null;
        try {
          inner = el.localName === "iframe" ? el.contentDocument?.activeElement : null;
        } catch {}
        if (!inner) return el;
        el = inner;
      }
    }
  };
  const keyEvent = (type, el, key, held) => {
    const keyCode = KEY_CODES[key] ?? (key.length === 1 ? key.toUpperCase().charCodeAt(0) : 0);
    const event = new (viewOf(el).KeyboardEvent)(type, {
      key,
      code: codeOf(key),
      bubbles: true,
      cancelable: true,
      composed: true,
      view: viewOf(el),
      keyCode,
      which: keyCode,
      ...held,
    });
    return el.dispatchEvent(event);
  };
  const tabbable = (doc) =>
    everyElement(
      doc,
      (el) => el.tabIndex >= 0 && isVisible(el) && isEnabled(el) && el !== doc.body,
    );
  // What the key does by default. Page scripts already had their say in `keydown`.
  const keyDefault = (el, key, held) => {
    const doc = el.ownerDocument;
    const text = "value" in el && (isTextInput(el) || el.localName === "textarea");
    const writable = (text && !el.readOnly) || el.isContentEditable;
    const command = held.ctrlKey || held.metaKey;
    if (command) {
      const name = { a: "selectAll", z: "undo", y: "redo", x: "cut", c: "copy" }[key.toLowerCase()];
      if (name === "selectAll" && text) el.select();
      else if (name) doc.execCommand(name);
      return;
    }
    if (key.length === 1) {
      if (writable) insertText(el, key);
      else if (
        key === " " &&
        (el.localName === "button" || ["checkbox", "radio"].includes(el.type))
      )
        el.click();
      else if (key === " " && !text) doc.defaultView.scrollBy(0, doc.defaultView.innerHeight * 0.9);
      return;
    }
    if (key === "Enter") {
      if (el.localName === "textarea") insertText(el, "\n");
      else if (el.isContentEditable)
        doc.execCommand(held.shiftKey ? "insertLineBreak" : "insertParagraph");
      else if (["a", "button", "summary"].includes(el.localName) || el.type === "submit")
        el.click();
      else if (el.form && el.localName === "input") {
        changed(el, "change");
        const button = el.form.querySelector(
          'button:not([type]),button[type="submit"],input[type="submit"],input[type="image"]',
        );
        if (button) button.click();
        else el.form.requestSubmit();
      }
      return;
    }
    if (key === "Tab") {
      const stops = tabbable(doc);
      const at = stops.indexOf(el);
      const next = stops[(at + (held.shiftKey ? -1 : 1) + stops.length) % stops.length];
      next?.focus();
      if (next && isTextInput(next)) next.select?.();
      return;
    }
    if (key === "Backspace" || key === "Delete") {
      if (writable) doc.execCommand(key === "Backspace" ? "delete" : "forwardDelete");
      return;
    }
    const direction = {
      ArrowLeft: ["backward", "character"],
      ArrowRight: ["forward", "character"],
      ArrowUp: ["backward", "line"],
      ArrowDown: ["forward", "line"],
      Home: ["backward", "lineboundary"],
      End: ["forward", "lineboundary"],
    }[key];
    if (direction && el.localName === "select") {
      const next = el.selectedIndex + (direction[0] === "forward" ? 1 : -1);
      if (next >= 0 && next < el.options.length) {
        el.selectedIndex = next;
        changed(el);
        changed(el, "change");
      }
    } else if (direction && ["number", "range"].includes(el.type) && direction[1] === "line") {
      direction[0] === "forward" ? el.stepDown() : el.stepUp();
      changed(el);
      changed(el, "change");
    } else if (direction && el.type === "radio" && el.name) {
      const group = [
        ...doc.querySelectorAll(`input[type=radio][name="${CSS.escape(el.name)}"]`),
      ].filter(isEnabled);
      const step = direction[0] === "forward" ? 1 : -1;
      const next = group[(group.indexOf(el) + step + group.length) % group.length];
      next.focus();
      next.click();
    } else if (direction && writable) {
      const selection = doc.defaultView.getSelection();
      if (text && el.selectionStart !== null) moveCaret(el, key, held.shiftKey);
      else selection.modify?.(held.shiftKey ? "extend" : "move", ...direction);
    } else if (!writable) {
      const view = doc.defaultView;
      const page = view.innerHeight * 0.9;
      const by = {
        ArrowUp: [0, -40],
        ArrowDown: [0, 40],
        ArrowLeft: [-40, 0],
        ArrowRight: [40, 0],
        PageUp: [0, -page],
        PageDown: [0, page],
        Home: [0, -1e7],
        End: [0, 1e7],
      }[key];
      if (by) view.scrollBy({ left: by[0], top: by[1], behavior: "instant" });
    }
  };
  const moveCaret = (el, key, extend) => {
    const { selectionStart: start, selectionEnd: end, value } = el;
    const back = el.selectionDirection === "backward";
    const caret = back ? start : end;
    const anchor = back ? end : start;
    const lineStart = value.lastIndexOf("\n", caret - 1) + 1;
    const lineEnd = value.indexOf("\n", caret) < 0 ? value.length : value.indexOf("\n", caret);
    const to = {
      ArrowLeft: !extend && start !== end ? start : Math.max(0, caret - 1),
      ArrowRight: !extend && start !== end ? end : Math.min(value.length, caret + 1),
      ArrowUp: Math.min(Math.max(0, lineStart - 1), caret),
      ArrowDown: Math.min(value.length, lineEnd + 1),
      Home: lineStart,
      End: lineEnd,
    }[key];
    if (!extend) el.setSelectionRange(to, to);
    else
      el.setSelectionRange(
        Math.min(anchor, to),
        Math.max(anchor, to),
        to < anchor ? "backward" : "forward",
      );
  };
  const press = (el, chord) => {
    const parts = chord === "+" ? ["+"] : chord.split(/\+(?!$)/u);
    const last = parts.pop();
    const held = modifiersOf(parts);
    let key = { Space: " ", Esc: "Escape", Return: "Enter" }[last] ?? last;
    if (held.shiftKey && /^[a-z]$/u.test(key)) key = key.toUpperCase();
    if (keyEvent("keydown", el, key, held)) keyDefault(el, key, held);
    keyEvent("keyup", el.isConnected ? el : activeElement(), key, held);
  };
  const typeInto = (el, text) => {
    for (const character of text) {
      const key = character === "\n" ? "Enter" : character;
      if (keyEvent("keydown", el, key, {})) keyDefault(el, key, {});
      keyEvent("keyup", el, key, {});
    }
  };
  const caretToEnd = (el) => {
    if (composedContains(el, activeElement())) return;
    el.focus({ preventScroll: true });
    if (el.isContentEditable) {
      const selection = viewOf(el).getSelection();
      selection.selectAllChildren(el);
      selection.collapseToEnd();
    } else if (el.setSelectionRange && !TYPED_ONLY.has(el.type) && el.type !== "email")
      el.setSelectionRange(el.value.length, el.value.length);
  };
  const drag = (from, to) => {
    const View = viewOf(from.el);
    const dataTransfer = new View.DataTransfer();
    const held = { button: 0, buttons: 1 };
    moveTo(from.el, from.point);
    mouse("pointerdown", from.el, from.point, held);
    mouse("mousedown", from.el, from.point, held);
    const source = from.el.closest('[draggable="true"],a[href],img');
    const fire = (type, el, point) =>
      el.dispatchEvent(
        new View.DragEvent(type, {
          bubbles: true,
          cancelable: true,
          composed: true,
          view: View,
          clientX: point.x,
          clientY: point.y,
          dataTransfer,
        }),
      );
    const native = source && fire("dragstart", source, from.point);
    for (let step = 1; step <= 12; step += 1) {
      const point = {
        x: from.point.x + ((to.point.x - from.point.x) * step) / 12,
        y: from.point.y + ((to.point.y - from.point.y) * step) / 12,
      };
      const over = deepest(document, point.x, point.y) ?? to.el;
      if (native) fire("dragover", over, point);
      else {
        mouse("pointermove", over, point, held);
        mouse("mousemove", over, point, held);
      }
    }
    if (native) {
      fire("dragenter", to.el, to.point);
      if (!fire("dragover", to.el, to.point)) fire("drop", to.el, to.point);
      fire("dragend", source, to.point);
    }
    mouse("pointerup", to.el, to.point, { button: 0, buttons: 0 });
    mouse("mouseup", to.el, to.point, { button: 0, buttons: 0 });
  };
  const scroller = (el) => {
    for (
      let node = el;
      node && node !== document.body;
      node = node.parentElement ?? node.getRootNode().host
    ) {
      const overflow = styleOf(node).overflowY + styleOf(node).overflowX;
      if (
        /auto|scroll/u.test(overflow) &&
        (node.scrollHeight > node.clientHeight || node.scrollWidth > node.clientWidth)
      )
        return node;
    }
    return document.scrollingElement;
  };

  // ── snapshot ───────────────────────────────────────────────────────────────
  const snapshot = ({ interactive, within, maxChars = 24_000 } = {}) => {
    refs = new Map();
    const lines = [];
    let size = 0;
    let truncated = false;
    const quote = (text) => JSON.stringify(cut(text, 200));
    const add = (depth, line) => {
      if (size > maxChars) {
        truncated = true;
        return;
      }
      const full = `${"  ".repeat(depth)}- ${line}`;
      size += full.length + 1;
      lines.push(full);
    };
    const walk = (node, depth) => {
      if (truncated) return;
      if (node.nodeType === 3) {
        const text = squash(node.data);
        if (text && !interactive) add(depth, `text: ${cut(text, 500)}`);
        return;
      }
      if (!isElement(node)) return;
      if (["script", "style", "noscript", "template", "head"].includes(node.localName)) return;
      if (node.getAttribute("aria-hidden") === "true") return;
      const rendered = isRendered(node);
      if (!rendered && styleOf(node).display === "none") return;
      const role = roleOf(node);
      const shown =
        role && role !== "presentation" && rendered && (!interactive || INTERACTIVE.has(role));
      if (!shown) {
        for (const child of childrenOf(node)) walk(child, depth);
        return;
      }
      const ref = `e${refs.size + 1}`;
      refs.set(ref, node);
      const name = nameOf(node);
      const states = [];
      if (!isEnabled(node)) states.push("disabled");
      if (["checkbox", "radio", "switch", "menuitemcheckbox", "menuitemradio"].includes(role))
        states.push(checkedOf(node) ? "checked" : "unchecked");
      if (node.hasAttribute("aria-expanded"))
        states.push(node.getAttribute("aria-expanded") === "true" ? "expanded" : "collapsed");
      if (node.getAttribute("aria-selected") === "true" || (role === "option" && node.selected))
        states.push("selected");
      if (role === "heading")
        states.push(`level=${node.getAttribute("aria-level") ?? node.localName.slice(1)}`);
      if (node === activeElement()) states.push("focused");
      let value = "";
      if (
        "value" in node &&
        ["textbox", "searchbox", "combobox", "spinbutton", "slider"].includes(role)
      ) {
        const text = node.localName === "select" ? node.selectedOptions[0]?.label : node.value;
        if (text) value = node.type === "password" ? ": [hidden]" : `: ${quote(squash(text))}`;
      }
      const plain = !childrenOf(node).some((child) => isElement(child) && roleOf(child));
      const leaf = NAMED_BY_CONTENT.has(role) && plain;
      const text = role === "paragraph" || role === "listitem" ? squash(textOf(node)) : "";
      const said = plain && text && !name ? `: ${cut(text, 500)}` : "";
      add(
        depth,
        `${role}${name ? ` ${quote(name)}` : ""}${states.map((state) => ` [${state}]`).join("")} [ref=${ref}]${value}${said}`,
      );
      if (leaf || said || "value" in node) {
        if (node.localName === "select" && !interactive)
          for (const option of [...node.options].slice(0, 50))
            add(
              depth + 1,
              `option ${quote(squash(option.label))}${option.selected ? " [selected]" : ""}`,
            );
        return;
      }
      let children = childrenOf(node);
      if (node.localName === "iframe") {
        try {
          children = node.contentDocument ? [node.contentDocument.body] : [];
        } catch {
          children = [];
        }
      }
      for (const child of children) walk(child, depth + 1);
    };
    walk(within ? one(within) : (document.body ?? document.documentElement), 0);
    if (truncated) lines.push("- (truncated: pass a locator or interactive: true)");
    return lines.join("\n");
  };

  // ── operations the host calls ──────────────────────────────────────────────
  const waiting = new Map();
  let nextWait = 0;
  const wrapJson = (value) => (value === undefined ? null : value);
  const READS = {
    count: ({ steps }) => find(steps).length,
    text: ({ steps }) => one(steps).textContent,
    innerText: ({ steps }) => one(steps).innerText,
    html: ({ steps }) => one(steps).innerHTML,
    value: ({ steps }) => {
      const el = one(steps);
      if (el.type === "password") throw new Failure("BrowserCredentialUseUnavailable");
      return el.value;
    },
    attribute: ({ steps, name }) => one(steps).getAttribute(name),
    texts: ({ steps, inner }) =>
      find(steps).map((el) => (inner ? el.innerText : el.textContent) ?? ""),
    box: ({ steps }) => {
      const box = one(steps).getBoundingClientRect();
      return { x: box.x, y: box.y, width: box.width, height: box.height };
    },
    checked: ({ steps }) => checkedOf(one(steps)),
    enabled: ({ steps }) => isEnabled(one(steps)),
    editable: ({ steps }) => isEnabled(one(steps)) && isEditable(one(steps)),
    visible: ({ steps }) => {
      const found = find(steps);
      if (found.length > 1) throw new Failure("BrowserTargetAmbiguous", `${found.length} matches`);
      return found.length === 1 && isVisible(found[0]);
    },
    content: () => document.documentElement.outerHTML,
    snapshot,
  };
  const ACTIONS = {
    click: (input) => {
      const { el, point } = ready(input.steps, input);
      clickAt(el, point, input);
    },
    hover: (input) => {
      const { el, point } = ready(input.steps, input);
      moveTo(el, point, modifiersOf(input.modifiers));
    },
    fill: (input) => {
      const { el } = ready(input.steps, { ...input, editable: true });
      fill(el, input.text);
    },
    type: (input) => {
      const { el } = ready(input.steps, { ...input, editable: true });
      caretToEnd(el);
      typeInto(el, input.text);
    },
    press: (input) => {
      const { el } = ready(input.steps, { ...input, force: true });
      el.focus({ preventScroll: true });
      press(activeElement(), input.key);
    },
    select: (input) => select(ready(input.steps, input).el, input.values),
    check: (input) => {
      const { el, point } = ready(input.steps, input);
      if (checkedOf(el) !== input.checked) clickAt(el, point);
      if (checkedOf(el) !== input.checked) throw new Failure("BrowserInputUnsupported");
    },
    focus: (input) => one(input.steps).focus({ preventScroll: true }),
    blur: (input) => one(input.steps).blur(),
    selectText: (input) => {
      const el = one(input.steps);
      if (el.select) el.select();
      else viewOf(el).getSelection().selectAllChildren(el);
    },
    reveal: (input) => one(input.steps).scrollIntoView({ block: "center", behavior: "instant" }),
    drag: (input) => {
      const to = ready(input.to, input);
      const from = ready(input.steps, input);
      drag(from, { el: to.el, point: centerOf(to.el) });
    },
    dispatch: (input) => {
      const el = one(input.steps);
      el.dispatchEvent(
        new (viewOf(el).CustomEvent)(input.type, {
          bubbles: true,
          cancelable: true,
          composed: true,
        }),
      );
    },
    waitFor: ({ steps, state = "visible" }) => {
      const found = find(steps);
      if (state === "detached" && !found.length) return;
      if (state === "hidden" && !found.some(isVisible)) return;
      if (state === "attached" && found.length) return;
      if (state === "visible") {
        if (!found.length) throw new Failure("BrowserTargetNotFound");
        if (found.length > 1)
          throw new Failure("BrowserTargetAmbiguous", `${found.length} matches`);
        if (isVisible(found[0])) return;
        throw new Failure("BrowserTargetNotVisible");
      }
      throw new Failure(state === "attached" ? "BrowserTargetNotFound" : "BrowserTimeout");
    },
    scroll: ({ steps, dx = 0, dy = 0, point }) => {
      const el = steps
        ? one(steps)
        : ((point && deepest(document, point.x, point.y)) ?? document.scrollingElement);
      const box = scroller(el);
      const at = point ?? centerOf(el);
      const wheel = new WheelEvent("wheel", {
        bubbles: true,
        cancelable: true,
        composed: true,
        deltaX: dx,
        deltaY: dy,
        clientX: at.x,
        clientY: at.y,
      });
      if (el.dispatchEvent(wheel)) box.scrollBy({ left: dx, top: dy, behavior: "instant" });
      return {
        x: box.scrollLeft,
        y: box.scrollTop,
        atEnd: box.scrollTop + box.clientHeight >= box.scrollHeight - 1,
      };
    },
    mouse: ({ action, point, ...more }) => {
      const el = deepest(document, point.x, point.y) ?? document.body;
      if (action === "move") moveTo(el, point);
      else if (action === "click") clickAt(el, point, more);
      else {
        const type = action === "down" ? "down" : "up";
        const buttons = { button: 0, buttons: type === "down" ? 1 : 0 };
        mouse(`pointer${type}`, el, point, buttons);
        mouse(`mouse${type}`, el, point, buttons);
      }
    },
    keyboard: ({ action, text }) => {
      const el = activeElement();
      if (action === "press") press(el, text);
      else if (action === "insertText") insertText(el, text);
      else typeInto(el, text);
    },
    uploadPart: ({ id, index, data }) => {
      const parts = uploads.get(id) ?? [];
      parts[index] = (parts[index] ?? "") + data;
      uploads.set(id, parts);
    },
    upload: ({ steps, id, files }) => {
      const el = one(steps);
      if (el.localName !== "input" || el.type !== "file")
        throw new Failure("BrowserTargetNotEditable");
      if (!isEnabled(el)) throw new Failure("BrowserTargetNotEnabled");
      if (files.length > 1 && !el.multiple) throw new Failure("BrowserInvalidArguments");
      const parts = uploads.get(id) ?? [];
      uploads.delete(id);
      const transfer = new DataTransfer();
      files.forEach((file, index) => {
        const bytes = Uint8Array.from(atob(parts[index] ?? ""), (c) => c.charCodeAt(0));
        transfer.items.add(new File([bytes], file.name, { type: file.type }));
      });
      el.files = transfer.files;
      changed(el);
      changed(el, "change");
      return { count: el.files.length, name: nameOf(el) };
    },
  };
  const uploads = new Map();

  const api = {
    /** Runs one operation; `{ code }` names why it could not run. */
    call(name, input, agentMs) {
      agentUntil = Date.now() + agentMs;
      try {
        const run = READS[name] ?? ACTIONS[name];
        if (!run) return { code: "BrowserInputUnsupported" };
        return { value: wrapJson(run(input)) };
      } catch (error) {
        if (error instanceof Failure) return { code: error.code };
        return {
          code: "BrowserEvaluationFailed",
          detail: cut(String(error?.message ?? error), 500),
        };
      }
    },
    /** Runs agent code in the page. A promise is collected with `take`. */
    evaluate(run, steps, all, agentMs) {
      agentUntil = Date.now() + agentMs;
      try {
        const target = steps ? (all ? find(steps) : one(steps)) : undefined;
        const value = run(target);
        if (typeof value?.then !== "function") return { value: wrapJson(value) };
        const id = (nextWait += 1);
        value.then(
          (settled) => waiting.set(id, { value: wrapJson(settled) }),
          (error) =>
            waiting.set(id, {
              code: "BrowserEvaluationFailed",
              detail: cut(String(error?.message ?? error), 500),
            }),
        );
        return { pending: id };
      } catch (error) {
        if (error instanceof Failure) return { code: error.code };
        return {
          code: "BrowserEvaluationFailed",
          detail: cut(String(error?.message ?? error), 500),
        };
      }
    },
    take(id, agentMs) {
      agentUntil = Date.now() + agentMs;
      const settled = waiting.get(id);
      waiting.delete(id);
      return settled ?? { pending: id };
    },
    /** Marks this document, so the host can tell when the next one replaced it. */
    mark(token) {
      api.token = token;
      return { value: true };
    },
    state(agentMs) {
      if (agentMs) agentUntil = Date.now() + agentMs;
      return {
        value: {
          token: api.token ?? null,
          url: location.href,
          title: document.title,
          ready: document.readyState,
          leaving: Date.now() - leavingAt < 5000,
          idle: inflight <= 0 && Date.now() - lastNetworkAt >= 500,
          icon: document.querySelector('link[rel~="icon"]')?.href ?? null,
          viewport: { width: innerWidth, height: innerHeight, deviceScaleFactor: devicePixelRatio },
          document: {
            width: document.documentElement.scrollWidth,
            height: document.documentElement.scrollHeight,
          },
        },
      };
    },
    drain() {
      const taken = { logs, dropped, dialogs };
      logs = [];
      dropped = 0;
      dialogs = [];
      return { value: taken };
    },
  };
  Object.defineProperty(window, "__saintBrowser", { value: api, enumerable: false });
})();
