function (path, index, action, name, expected) {
    "use strict";

    // English top-document profiles. Provider DOM and device semantics still
    // need consented verification. Follow only structural wrappers, with
    // separate paths for guest controls and in-call chrome.
    const provider = new URL(path);
    const teams = provider.hostname === "teams.microsoft.com";
    const lightTeams = teams && provider.pathname === "/light-meetings/launch";
    const field = teams ? "Enter name" : "Your name";
    const namePlaceholder = lightTeams ? "Type your name" : field;
    const camera = ["Turn on camera", "Turn off camera"];
    const microphone = ["Turn on microphone", "Turn off microphone"];
    const declineDevices = "Continue without audio or video";
    const buttons = teams ? ["Continue on this browser", "Join now"] :
        ["Ask to join", ...camera, ...microphone];
    const encoder = new TextEncoder();
    const pending = globalThis.callperchGuestObservation;
    delete globalThis.callperchGuestObservation;

    function lightDevice(element) {
        return lightTeams && element instanceof HTMLInputElement && element.type === "checkbox" &&
            element.getAttribute("role") === "switch" &&
            ["toggle-video", "toggle-mute"].includes(element.getAttribute("data-tid"));
    }

    function visible(element) {
        const visibility = {opacityProperty: true, visibilityProperty: true, contentVisibilityAuto: true};
        // Fluent renders the semantic switch as a transparent input over its
        // visible widget. The input and its surrounding widget must exist.
        const transparentSwitch = lightDevice(element);
        if (!element.checkVisibility({...visibility, opacityProperty: !transparentSwitch}) ||
            (transparentSwitch && !element.parentElement?.checkVisibility(visibility))) {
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

    function hitTarget(element) {
        const rect = element.getBoundingClientRect();
        const x = (Math.max(0, rect.left) + Math.min(innerWidth, rect.right)) / 2;
        const y = (Math.max(0, rect.top) + Math.min(innerHeight, rect.bottom)) / 2;
        return element.contains(document.elementFromPoint(x, y));
    }

    function actionable(element) {
        return !element.matches(":disabled") && !element.readOnly &&
            !element.closest('[aria-disabled="true"]') && hitTarget(element);
    }

    // Limit both tree walks and the amount of button text read. No full-page
    // queries, computed accessible names, or reads of general page text.
    function walk(parent, visit, maxDepth = 10) {
        const queue = [[parent, 0]];
        let remaining = 512;
        for (let i = 0; i < queue.length; i++) {
            const [element, depth] = queue[i];
            if (element !== parent && (!visible(element) || element.hasAttribute("contenteditable") ||
                element.hasAttribute("aria-live") || !visit(element))) continue;
            const children = element.children;
            if (children.length > remaining || (depth === maxDepth && children.length)) return false;
            remaining -= children.length;
            for (const child of children) queue.push([child, depth + 1]);
        }
        return true;
    }

    function wrapper(element) {
        const role = element.getAttribute("role");
        return ["DIV", "SPAN", "MAIN", "SECTION", "FORM"].includes(element.tagName) &&
            [null, "main", "none", "presentation", "group"].includes(role) &&
            !element.hasAttribute("aria-label") && !element.hasAttribute("aria-labelledby");
    }

    function buttonLabel(element) {
        if (!(element instanceof HTMLButtonElement) ||
            ![null, "button"].includes(element.getAttribute("role")) ||
            element.hasAttribute("aria-labelledby")) return null;
        const aria = element.getAttribute("aria-label");
        if (aria !== null) return aria;
        let label = "";
        let remaining = 32;
        const stack = [element];
        while (stack.length) {
            const child = stack.pop();
            if (child.nodeType === 3) {
                if (child.data.length + label.length > 64) return null;
                label += child.data;
            } else if (child === element || (child.tagName === "SPAN" && visible(child))) {
                const children = child.childNodes;
                if (children.length > remaining) return null;
                remaining -= children.length;
                for (let i = children.length - 1; i >= 0; i--) stack.push(children[i]);
            }
        }
        return label.trim().replace(/\s+/g, " ");
    }

    function describe(element) {
        const aria = element.getAttribute("aria-label");
        const placeholder = element.getAttribute("placeholder");
        const role = element.getAttribute("role");
        const tid = element.getAttribute("data-tid");
        const state = element.getAttribute("aria-checked");
        const pressed = element.hasAttribute("aria-pressed");
        let node;
        if (element instanceof HTMLInputElement && element.type === "text" &&
            (!lightTeams || tid === "prejoin-display-name-input") &&
            [aria, placeholder].includes(namePlaceholder)) {
            if (![null, "textbox"].includes(role) || (aria !== null && (lightTeams || aria !== field)) ||
                (placeholder !== null && placeholder !== namePlaceholder) ||
                element.value.length > 256 || encoder.encode(element.value).length > 256) return false;
            node = {role: "textbox", label: field, value: element.value};
        } else if (teams && ["toggle-video", "toggle-mute"].includes(tid)) {
            const label = tid === "toggle-video" ? "Camera" : "Microphone";
            if ((aria !== null && aria !== label) || pressed) return false;
            let checked;
            if (element instanceof HTMLInputElement && element.type === "checkbox" &&
                (lightTeams ? role === "switch" : [null, "checkbox", "switch"].includes(role)) &&
                !element.indeterminate) {
                checked = element.checked;
                if (state !== null && state !== String(checked)) return false;
            } else if (!lightTeams && element instanceof HTMLButtonElement && element.type === "button" &&
                role === "switch" && ["true", "false"].includes(state)) {
                checked = state === "true";
            } else {
                return false;
            }
            node = {role: "switch", label, checked};
        } else {
            if (lightTeams && (aria !== "Join now" || element.type !== "button")) return false;
            const label = buttonLabel(element);
            if (!buttons.includes(label)) return null;
            if (teams && tid !== (label === buttons[0] ? "joinOnWeb" : "prejoin-join-button")) {
                return null;
            }
            if ((element.type !== "button" && (element.form || element.hasAttribute("type"))) ||
                state !== null || pressed) return false;
            if (camera.includes(label) || microphone.includes(label)) {
                const muted = element.getAttribute("data-is-muted");
                const off = label === camera[0] || label === microphone[0];
                if (aria !== label || (muted !== null && muted !== String(off))) return false;
            }
            node = {role: "button", label};
        }
        if (element.hasAttribute("aria-labelledby")) return false;
        return {value: null, checked: null, ...node, enabled: actionable(element)};
    }

    function teamsRegion(element, tid) {
        return element.tagName === "DIV" && element.getAttribute("role") === "region" &&
            element.getAttribute("data-tid") === tid;
    }

    function permissionDialog(element) {
        return element.tagName === "DIV" && element.getAttribute("role") === "alertdialog" &&
            element.getAttribute("aria-modal") === "true" &&
            element.getAttribute("data-tid") === "get-user-media-wrapper";
    }

    function collectPermission(evidence, root) {
        const elements = [];
        const complete = walk(root, element => {
            if (buttonLabel(element) !== declineDevices) return wrapper(element);
            if (element.type === "button") elements.push(element);
            return false;
        });
        if (!complete || elements.length !== 1) return {evidence};
        const [button] = elements;
        evidence.nodes = [{
            role: "button", label: declineDevices, value: null, checked: null,
            enabled: actionable(button),
        }];
        return {evidence, root, elements};
    }

    function lightRoomControls(toolbar) {
        const ids = ["hangup-button", "video-button", "mic-button"];
        const buttons = new Map();
        let unique = true;
        const complete = walk(toolbar, element => {
            if (!ids.includes(element.id)) return wrapper(element);
            if (!(element instanceof HTMLButtonElement) ||
                ![null, "button"].includes(element.getAttribute("role")) ||
                buttons.has(element.id)) {
                unique = false;
            } else {
                buttons.set(element.id, element);
            }
            return false;
        });
        if (!complete || !unique) return null;
        return buttons.size === ids.length && actionable(buttons.get(ids[0])) ?
            ids.map(id => buttons.get(id)) : [];
    }

    function collectLightTeams(evidence) {
        const roots = [];
        const dialogs = [];
        const lobbies = [];
        const toolbars = [];
        let mainCount = 0;
        if (!walk(document.body, element => {
            if (permissionDialog(element)) {
                dialogs.push(element);
                return false;
            }
            if (teamsRegion(element, "calling-lobby-screen")) {
                lobbies.push(element);
                return false;
            }
            const role = element.getAttribute("role");
            if (element.tagName === "MAIN" || role === "main") {
                mainCount++;
                return false;
            }
            if (element.tagName === "DIV" && role === "toolbar") {
                toolbars.push(element);
                return false;
            }
            if (!teamsRegion(element, "calling-prejoin-screen")) return wrapper(element);
            roots.push(element);
            return false;
        }) || dialogs.length > 1 || roots.length > 1 || lobbies.length > 1) return {evidence};
        if (lobbies.length) {
            if (roots.length || dialogs.length) return {evidence};
            evidence.nodes = [{
                role: "status", label: "Someone in the meeting should let you in soon",
                enabled: false, value: null, checked: null,
            }];
            return {evidence};
        }
        if (dialogs.length === 1) return collectPermission(evidence, dialogs[0]);
        const [root] = roots;
        if (!root) {
            // The meeting controls sit outside the main region in Teams Light.
            // The toolbar must contain all three native buttons. Never read
            // the main region, which can contain participant or chat content.
            const rooms = toolbars.map(lightRoomControls);
            if (mainCount > 1 || rooms.includes(null)) return {evidence};
            const matching = rooms.filter(controls => controls.length > 0);
            if (matching.length > 1) return {evidence};
            evidence.nodes = mainCount === 1 && matching.length === 1 ? [{
                role: "status", label: "You've joined the meeting",
                enabled: false, value: null, checked: null,
            }] : [];
            return {evidence};
        }

        const controlScopes = new Map([
            ["prejoin-display-name-input", "form"],
            ["toggle-video", "video"],
            ["toggle-mute", "audio"],
            ["prejoin-join-button", "form"],
        ]);
        const scopes = new Map([[root, "form"]]);
        const groups = new Set();
        const controls = new Map();
        let valid = true;
        // Teams nests the media regions and their groups inside the prejoin.
        // The deeper walk is still limited to this owner and these scopes.
        const complete = walk(root, element => {
            if (teamsRegion(element, "calling-prejoin-screen")) {
                valid = false;
                return false;
            }
            const scope = scopes.get(element.parentElement);
            const role = element.getAttribute("role");
            const aria = element.getAttribute("aria-label");
            const tid = element.getAttribute("data-tid");
            if (scope === "form" && role === "region") {
                scopes.set(element, "region");
                return true;
            }
            if (scope === "region" && !element.hasAttribute("aria-labelledby")) {
                const group = role === "toolbar" && aria === "Video options" ? "video" :
                    role === "radiogroup" && aria === "Audio options" ? "audio" : null;
                if (group) {
                    if (groups.has(group)) valid = false;
                    groups.add(group);
                    scopes.set(element, group);
                    return true;
                }
            }
            if (controlScopes.get(tid) === scope) {
                const node = describe(element);
                if (!node || controls.has(tid)) valid = false;
                else controls.set(tid, {element, node});
                return false;
            }
            if (!wrapper(element)) return false;
            scopes.set(element, scope);
            return true;
        }, 14);
        if (!complete || !valid) return {evidence};

        const matches = [...controlScopes.keys()].map(tid => controls.get(tid)).filter(Boolean);
        evidence.nodes = matches.map(({node}) => node);
        const canSubmit = matches.length === controlScopes.size && matches.every(({element, node}) => {
            if (node.role !== "switch") return node.enabled;
            return node.checked === false && (node.enabled || (element.disabled && hitTarget(element)));
        });
        return {evidence, root, elements: matches.map(({element}) => element), canSubmit};
    }

    function roomControls(toolbar) {
        const leave = [], video = [], audio = [];
        const complete = walk(toolbar, element => {
            if (wrapper(element)) return true;
            const label = buttonLabel(element);
            if (!label || element.getAttribute("aria-label") !== label ||
                !actionable(element)) return false;
            const id = element.id;
            if (teams) {
                if (id === "hangup-button" && label === "Leave") leave.push(element);
                if (id === "video-button" && ["Turn camera on", "Turn camera off"].includes(label)) video.push(element);
                if (id === "mic-button" && ["Mute mic", "Unmute mic"].includes(label)) audio.push(element);
            } else {
                if (label === "Leave call") leave.push(element);
                if (camera.includes(label)) video.push(element);
                if (microphone.includes(label)) audio.push(element);
            }
            return false;
        });
        if (!complete) return null;
        if (!leave.length) return [];
        if ([leave, video, audio].some(group => group.length !== 1)) return null;
        return [toolbar, ...leave, ...video, ...audio];
    }

    function collect() {
        const url = location.href;
        const evidence = {url: url.length <= 4096 ? url : "", nodes: null};
        if (window !== window.top || window.origin !== provider.origin ||
            url.split("?", 1)[0] !== path || !document.body ||
            document.visibilityState !== "visible") {
            return {evidence};
        }
        if (lightTeams) return collectLightTeams(evidence);

        const roots = [];
        if (!walk(document.body, element => {
            if (element.tagName === "MAIN" || element.getAttribute("role") === "main") {
                roots.push(element);
                return false;
            }
            return wrapper(element);
        }) || roots.length > 1) return {evidence};

        const [root] = roots;
        const elements = [];
        const nodes = [];
        let toolbar;
        let valid = true;
        if (root && !walk(root, element => {
            const role = element.getAttribute("role");
            if (element.tagName === "MAIN" || role === "main") {
                valid = false;
            } else if (role === "toolbar") {
                if (toolbar) valid = false;
                toolbar = element;
            } else {
                const node = describe(element);
                if (node === null) return wrapper(element);
                if (node === false) valid = false;
                else {
                    elements.push(element);
                    nodes.push(node);
                }
            }
            return false;
        })) return {evidence};

        // An exact in-call control set can establish admission. Missing or
        // disappearing controls alone cannot establish a lifecycle outcome.
        if (!valid) return {evidence};
        const room = toolbar ? roomControls(toolbar) : [];
        if (room === null || nodes.length + room.length > 64) return {evidence};
        // Keep evidence and node identities aligned, including each control
        // corroborating the same non-actionable room observation.
        for (const element of room) {
            elements.push(element);
            nodes.push({role: "status", label: teams ? "You've joined the meeting" : "You're in the meeting",
                enabled: false, value: null, checked: null});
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
    if (lightTeams && action === "submit" &&
        (!current.canSubmit || current.evidence.nodes[index].label !== "Join now")) {
        return false;
    }
    if (action === "decline_devices" &&
        (!lightTeams || !permissionDialog(current.root) || buttonLabel(target) !== declineDevices)) {
        return false;
    }
    if (action === "name" && target instanceof HTMLInputElement) {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(target, name);
        target.dispatchEvent(new Event("input", {bubbles: true}));
        return true;
    }
    if (action === "device" && target instanceof HTMLInputElement && target.type === "checkbox") {
        target.click();
        return true;
    }
    if (["continue", "decline_devices", "device", "submit"].includes(action) && target instanceof HTMLButtonElement) {
        target.click();
        return true;
    }
    return false;
}
