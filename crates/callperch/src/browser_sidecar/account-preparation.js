function prepareTeamsMeeting({state, request, controls, inputs, join, labels, visible, enabled, click, identity}) {
    const matchesField = (node, pattern) => [
        node.getAttribute("aria-label"),
        ...Array.from(node.labels || []).filter(visible).map(label => label.innerText),
    ].some(label => pattern.test((label || "").trim()));
    const ids = inputs.filter(node => matchesField(node, /^meeting id$/i));
    const codes = inputs.filter(node => matchesField(node, /^passcode$/i));
    if (!ids.length && !codes.length && !state.filled) {
        if (join.length) return "identity_required";
        const triggers = controls.filter(node => labels(node).some(label => /^join with a meeting id$/i.test(label)));
        if (triggers.length !== 1 || state.openedForm) return "wait";
        const selected = identity(true);
        if (selected !== "verified") return selected;
        state.openedForm = click(triggers[0], () => identity() === "verified");
        state.openedAccount = null;
        return "wait";
    }
    if (!state.openedForm || ids.length !== 1 || codes.length !== 1 || ids[0] === codes[0]) {
        return "identity_required";
    }
    const [id] = ids;
    const [code] = codes;
    const scope = id.closest('form,[role="dialog"]');
    if (!scope || scope !== code.closest('form,[role="dialog"]') || !visible(scope) ||
        join.some(node => !scope.contains(node)) ||
        !enabled(id) || !enabled(code) || id.readOnly || code.readOnly) return "identity_required";
    const submit = controls.filter(node => scope.contains(node) &&
        labels(node).some(label => /^(join|join now|join meeting|join a meeting)$/i.test(label)));
    if (submit.length !== 1) return "identity_required";
    const [button] = submit;
    const selected = identity(true);
    if (selected !== "verified") return selected;
    if (!state.filled) {
        state.filled = {id, code, scope, button};
        const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set;
        for (const [input, value] of [[id, request.meetingId], [code, request.passcode]]) {
            setValue.call(input, value);
            input.dispatchEvent(new Event("input", {bubbles: true}));
            input.dispatchEvent(new Event("change", {bubbles: true}));
        }
        return "wait";
    }
    const exactValues = () => enabled(id) && enabled(code) && scope.contains(id) && scope.contains(code) &&
        id.value === request.meetingId && code.value === request.passcode;
    const filled = state.filled;
    if (filled.id !== id || filled.code !== code || filled.scope !== scope || filled.button !== button ||
        !exactValues()) return "identity_required";
    if (!enabled(button)) return "wait";
    if (!click(button, () => identity() === "verified" && exactValues() && scope.contains(button))) {
        return "identity_required";
    }
    state.filled = null;
    state.submittedScope = scope;
    state.openedAccount = null;
    return "form_submitted";
}
