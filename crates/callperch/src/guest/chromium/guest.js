function (path, index, action, name, expected) {
    "use strict";

    // Synthetic profiles. The root/child markers, button types, roles, labels, device
    // semantics and status placement are guesses for final provider verification.
    // The marker contract is a dedicated top-level provider surface with direct
    // control/status children. Never walk chat, roster, room content, shadow
    // roots or frames. A layout outside this contract cannot produce an action.
    const host = new URL(path).hostname;
    const pending = globalThis.callperchGuestObservation;
    delete globalThis.callperchGuestObservation;

    function visible(element) {
        if (!element.checkVisibility({opacityProperty: true, visibilityProperty: true, contentVisibilityAuto: true})) {
            return false;
        }
        for (let ancestor = element; ancestor; ancestor = ancestor.parentElement) {
            if (ancestor.hidden || ancestor.inert || ancestor.getAttribute("aria-hidden") === "true") {
                return false;
            }
        }
        const rect = element.getBoundingClientRect();
        return rect.width > 0 && rect.height > 0 && rect.bottom > 0 &&
            rect.right > 0 && rect.top < innerHeight && rect.left < innerWidth;
    }

    function actionable(element) {
        if (element.matches(":disabled") || element.readOnly ||
            element.closest('[aria-disabled="true"]')) {
            return false;
        }
        const rect = element.getBoundingClientRect();
        const x = (Math.max(0, rect.left) + Math.min(innerWidth, rect.right)) / 2;
        const y = (Math.max(0, rect.top) + Math.min(innerHeight, rect.bottom)) / 2;
        return element.contains(document.elementFromPoint(x, y));
    }

    function describe(element) {
        const explicitRole = element.getAttribute("role");
        const label = element.getAttribute("aria-label");
        if (!label || label.length > 256 || new TextEncoder().encode(label).length > 256 ||
            element.hasAttribute("aria-labelledby")) {
            return null;
        }
        const enabled = actionable(element);
        let role;
        let checked = null;
        let value = null;
        if (element instanceof HTMLButtonElement &&
            [null, "button", "switch"].includes(explicitRole)) {
            // An untyped/form-submit button has native effects beyond a UI toggle.
            if (element.type !== "button") return null;
            role = explicitRole ?? "button";
            const state = element.getAttribute("aria-checked");
            if (role === "switch") {
                if (state !== "true" && state !== "false") return null;
                checked = state === "true";
            } else if (state !== null || element.hasAttribute("aria-pressed")) {
                return null;
            }
        } else if (element instanceof HTMLInputElement && element.type === "text" &&
            [null, "textbox"].includes(explicitRole)) {
            role = "textbox";
            value = element.value;
            if (value.length > 256 || new TextEncoder().encode(value).length > 256) return null;
        } else if (["status", "alert"].includes(explicitRole)) {
            role = explicitRole;
        } else {
            return null;
        }
        return {role, label, enabled, value, checked};
    }

    function collect() {
        const url = location.href;
        const evidence = {url: url.length <= 4096 ? url : "", nodes: null};
        if (window !== window.top || window.origin !== new URL(path).origin ||
            url.split("?", 1)[0] !== path || !document.body ||
            document.visibilityState !== "visible") {
            return {evidence};
        }
        let root;
        const body = document.body.children;
        if (body.length > 256) return {evidence};
        for (const child of body) {
            if (child.hasAttribute("data-callperch-guest") && visible(child)) {
                if (root || child.getAttribute("data-callperch-guest") !== host) return {evidence};
                root = child;
            }
        }
        const elements = [];
        const nodes = [];
        if (root) {
            if (root.children.length > 128) return {evidence};
            for (const child of root.children) {
                if (!child.hasAttribute("data-callperch-cue") || !visible(child)) continue;
                if (nodes.length === 64) return {evidence};
                const node = describe(child);
                if (!node) return {evidence};
                elements.push(child);
                nodes.push(node);
            }
        }
        evidence.nodes = nodes;
        return {evidence, root, elements};
    }

    if (index === null) return true;
    const current = collect();
    if (index === undefined) {
        if (current.root && current.elements) {
            globalThis.callperchGuestObservation = {
                root: new WeakRef(current.root),
                elements: current.elements.map(element => new WeakRef(element)),
                expires: performance.now() + 2000,
            };
        }
        return current.evidence;
    }

    // Same task does the recheck and mutation. Compare every cue, including
    // the visible name and both device states, against the snapshot approved
    // by Rust. Refuse replaced nodes even when their labels match.
    if (current.evidence.url !== expected.url) return current.evidence.url;
    if (!pending || performance.now() > pending.expires || !current.elements ||
        pending.root.deref() !== current.root ||
        pending.elements.length !== current.elements.length ||
        pending.elements.some((ref, i) => ref.deref() !== current.elements[i]) ||
        current.evidence.nodes.length !== expected.nodes.length ||
        current.evidence.nodes.some((node, i) =>
            Object.keys(node).some(key => node[key] !== expected.nodes[i][key]))) {
        return false;
    }
    const target = current.elements[index];
    if (!target || !current.evidence.nodes[index].enabled) return false;
    if (action === "name" && target instanceof HTMLInputElement) {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(target, name);
        target.dispatchEvent(new Event("input", {bubbles: true}));
        return true;
    }
    if (["continue", "device", "submit"].includes(action) && target instanceof HTMLButtonElement) {
        target.click();
        return true;
    }
    return false;
}
