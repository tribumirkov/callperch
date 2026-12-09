function observeAccountMeeting(provider, url, account, entryRequested, request, prepareTeams) {
    const meet = provider === "meet";
    if (window !== window.top) return "unsupported_navigation";
    if (["https://accounts.google.com", "https://login.live.com",
        "https://login.microsoftonline.com"].includes(location.origin)) {
        return "identity_required";
    }
    const expected = new URL(url);
    if (location.href !== expected.href || !window.navigation) return "unsupported_navigation";

    // This state belongs to the capture target's isolated, top-level world.
    // Invalidate evidence even when an SPA navigation retains the document.
    let state = globalThis.callperchAccount;
    if (!state) {
        state = {redirected: false, entryRequested: false};
        globalThis.callperchAccount = state;
        window.navigation.addEventListener("navigate", () => { state.redirected = true; });
    }
    if (state.redirected || state.entryRequested !== entryRequested) return "unsupported_navigation";
    if (!meet && !request && !state.submittedScope && !state.prejoin) return "unsupported_navigation";

    const visible = node => node.checkVisibility({visibilityProperty: true, opacityProperty: true}) &&
        node.getBoundingClientRect().width > 0;
    const controls = Array.from(document.querySelectorAll('button,[role="button"]')).filter(visible);
    const labels = node => [node.getAttribute("aria-label"), node.getAttribute("title"), node.innerText]
        .map(label => (label || "").trim());
    const find = pattern => controls.filter(node => labels(node).some(label => pattern.test(label)));
    const enabled = node => node.isConnected && !node.matches(":disabled") &&
        node.getAttribute("aria-disabled") !== "true" && visible(node);
    // Observe the synchronous dispatch before the provider's event handler.
    const click = (node, verify = () => true) => {
        if (!enabled(node)) return false;
        let dispatched = false;
        const inspect = event => {
            if (event.target !== node) return;
            if (state.redirected || !verify()) {
                event.preventDefault();
                event.stopImmediatePropagation();
                return;
            }
            dispatched = true;
        };
        window.addEventListener("click", inspect, true);
        try {
            node.click();
        } finally {
            window.removeEventListener("click", inspect, true);
        }
        return dispatched;
    };

    const exactEmail = value => value.trim().toLowerCase() === account.toLowerCase();
    const identity = (open = false) => {
        if (meet) {
            const links = Array.from(document.querySelectorAll('a[aria-label^="Google Account:"][href]'))
                .filter(node => {
                    const href = new URL(node.href);
                    return visible(node) && href.origin === "https://accounts.google.com" &&
                        href.pathname === "/SignOutOptions";
                });
            if (links.length !== 1) return "identity_required";
            const label = links[0].getAttribute("aria-label").replace(/\s+/g, " ");
            const selected = /^Google Account: .+ \(([^()\s@]+@[^()\s@]+)\)$/.exec(label);
            return selected && exactEmail(selected[1]) ? "verified" : "identity_required";
        }

        const triggers = controls.filter(node => node.getAttribute("data-tid") === "me-control-avatar-trigger");
        if (triggers.length !== 1) return "identity_required";
        const trigger = triggers[0];
        // The avatar label can contain an email-shaped display name. Read the
        // active account email from its linked, visible account menu.
        if (trigger.getAttribute("aria-expanded") === "true") {
            state.openedAccount = null;
            const menus = Array.from(document.querySelectorAll('[data-tid="me-control-account-menu"]')).filter(visible);
            if (menus.length !== 1 || !menus[0].id || menus[0].id !== trigger.getAttribute("aria-controls")) {
                return "identity_required";
            }
            const emails = Array.from(menus[0].querySelectorAll('[data-tid="me-control-email"]')).filter(visible);
            return emails.length === 1 && exactEmail(emails[0].innerText || "") ? "verified" : "identity_required";
        }
        if (!open) return "identity_required";
        if (state.openedAccount !== trigger) {
            state.openedAccount = click(trigger) ? trigger : null;
        }
        return "wait";
    };

    const text = document.body?.innerText || "";
    const leave = find(/^(leave|leave call|leave the call|leave meeting|hang up)(\s*\(.*\))?$/i);
    const media = find(/^(mic|microphone|camera|mute|unmute|turn (on|off) (camera|microphone))\b/i);
    const participants = find(/^(people|participants)\b/i);
    const share = find(/^share( content| screen)?\b/i);
    const admitted = leave.length === 1 && (media.length > 0 || participants.length === 1 && share.length === 1);
    const lobby = /waiting (for.*let you in|in the lobby|for the host)|asking to join|someone.*(?:will|should) let you in/i.test(text);
    const join = find(/^(join now|ask to join|join meeting)$/i);
    const inputs = Array.from(document.querySelectorAll("input")).filter(visible);
    const guest = inputs.some(node => /^(your name|enter name|type your name)$/i
        .test(node.placeholder || node.getAttribute("aria-label") || ""));
    if (guest || (!entryRequested && (admitted || lobby))) return "identity_required";
    if (admitted && join.length) return "identity_required";
    if (admitted) return "admitted";
    if (/you were (removed|denied)|you've been removed/i.test(text)) return "removed";
    if (/the meeting has ended|you left the (call|meeting)/i.test(text)) return "ended";
    if (/you can.t join this video call|you aren.t allowed to join|the meeting link has expired/i.test(text)) {
        return "admission_denied";
    }
    if (lobby) return "lobby";
    if (entryRequested) return "wait";

    if (request) {
        if (state.submittedScope) return "identity_required";
        return prepareTeams({state, request, controls, inputs, join, labels, visible, enabled, click, identity});
    }
    if (join.length !== 1) return "wait";
    if (state.submittedScope?.isConnected && visible(state.submittedScope)) return "wait";
    const selected = identity(true);
    if (selected !== "verified") return selected;
    state.prejoin = true;
    state.submittedScope = null;
    if (!enabled(join[0]) ||
        find(/^(turn off microphone|turn off camera|mute mic|stop video)$/i).length) {
        return "prejoin";
    }
    const continueWithoutDevices = find(/^continue without audio or video$/i);
    if (!meet && continueWithoutDevices.length === 1) {
        click(continueWithoutDevices[0], () => identity() === "verified");
        return "prejoin";
    }
    if (continueWithoutDevices.length > 0) return "wait";
    if (!click(join[0], () => identity() === "verified")) return "identity_required";
    state.entryRequested = true;
    return "join_requested";
}
