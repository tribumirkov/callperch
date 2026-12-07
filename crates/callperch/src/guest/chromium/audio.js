(function (path, key, workletSource, teamsPasscode) {
    "use strict";
    if (window !== window.top) return;
    if (location.href.split("?", 1)[0] !== path) {
        const url = new URL(location.href);
        if (typeof teamsPasscode !== "string" ||
            url.origin !== "https://teams.microsoft.com" ||
            url.pathname !== "/light-meetings/launch" || url.hash ||
            url.searchParams.getAll("anon").length !== 1 || url.searchParams.get("anon") !== "true" ||
            url.searchParams.getAll("p").length !== 1 || url.searchParams.get("p") !== teamsPasscode) return;
    }

    const {
        RTCPeerConnection, RTCTrackEvent, RTCRtpReceiver, AudioContext, AudioWorkletNode,
        MediaStream, EventTarget, Blob, Uint8Array,
    } = window;
    if (!RTCPeerConnection || !RTCTrackEvent || !RTCRtpReceiver || !AudioContext ||
        !AudioWorkletNode || !window.navigation) {
        Object.defineProperty(window, "__callperchAudio", {value: () => null});
        return;
    }

    const getReceivers = RTCPeerConnection.prototype.getReceivers;
    const eventReceiver = Object.getOwnPropertyDescriptor(RTCTrackEvent.prototype, "receiver").get;
    const receiverTrack = Object.getOwnPropertyDescriptor(RTCRtpReceiver.prototype, "track").get;
    const listen = Function.call.bind(EventTarget.prototype.addEventListener);
    const unlisten = Function.call.bind(EventTarget.prototype.removeEventListener);
    const createElement = document.createElement.bind(document);
    const createURL = URL.createObjectURL.bind(URL);
    const revokeURL = URL.revokeObjectURL.bind(URL);

    const tracks = new Map();
    const peers = new Map();
    let state = "idle";
    let context;
    let worklet;
    let pending;
    let admittedUrl;

    // Only the CDP controller knows the per-session capability. The page can
    // see this entry point because the receiver constructor lives in its realm.
    Object.defineProperty(window, "__callperchAudio", {
        value: (capability, action, url, limit) => {
            if (capability !== key) return null;
            if (action === "start") return start(url, limit);
            if (action === "read") return read();
            return null;
        },
    });

    function detach(entry) {
        entry.source?.disconnect();
        if (entry.element) {
            entry.element.pause();
            entry.element.srcObject = null;
        }
        entry.source = null;
        entry.element = null;
    }

    function forget(track, entry) {
        detach(entry);
        for (const event of ["mute", "unmute", "ended"]) unlisten(track, event, entry.update);
        tracks.delete(track);
    }

    function stop() {
        if (state === "stopped") return;
        state = "stopped";
        pending?.(null);
        for (const [track, entry] of tracks) forget(track, entry);
        for (const [peer, entry] of peers) {
            unlisten(peer, "track", entry.receive);
            unlisten(peer, "connectionstatechange", entry.update);
        }
        peers.clear();
        worklet?.port.close();
        worklet?.disconnect();
        if (context && context.state !== "closed") context.close().catch(() => {});
    }

    function attach(track, entry) {
        if (!worklet || state !== "running" || entry.source || track.muted ||
            track.readyState !== "live") return;
        const stream = new MediaStream([track]);
        const element = createElement("audio");
        entry.element = element;
        element.muted = true;
        element.srcObject = stream;
        entry.source = context.createMediaStreamSource(stream);
        entry.source.connect(worklet);
        element.play().catch(stop);
    }

    function observe(peer, event) {
        if (state === "stopped" || event.isTrusted !== true || !(event instanceof RTCTrackEvent)) return;
        const receiver = eventReceiver.call(event);
        if (!getReceivers.call(peer).includes(receiver)) return;
        const track = receiverTrack.call(receiver);
        if (track.kind !== "audio" || track.readyState !== "live" || tracks.has(track)) return;
        if (tracks.size === 32) return stop();
        const entry = {
            peer,
            update() {
                try {
                    if (track.readyState === "ended") forget(track, entry);
                    else if (track.muted) detach(entry);
                    else attach(track, entry);
                } catch {
                    stop();
                }
            },
        };
        tracks.set(track, entry);
        for (const name of ["mute", "unmute", "ended"]) listen(track, name, entry.update);
        entry.update();
    }

    window.RTCPeerConnection = new Proxy(RTCPeerConnection, {
        construct(target, args, newTarget) {
            const peer = Reflect.construct(target, args, newTarget);
            if (state === "stopped") return peer;
            if (peers.size === 32) {
                stop();
                return peer;
            }
            const entry = {
                receive: event => observe(peer, event),
                update() {
                    if (peer.connectionState !== "closed" && peer.connectionState !== "failed") return;
                    unlisten(peer, "track", entry.receive);
                    unlisten(peer, "connectionstatechange", entry.update);
                    peers.delete(peer);
                    for (const [track, observed] of tracks) {
                        if (observed.peer === peer) forget(track, observed);
                    }
                },
            };
            peers.set(peer, entry);
            listen(peer, "track", entry.receive);
            listen(peer, "connectionstatechange", entry.update);
            return peer;
        },
    });

    listen(window, "pagehide", stop);
    listen(window.navigation, "navigate", () => { if (state !== "idle") stop(); });
    listen(window.navigation, "currententrychange", () => { if (state !== "idle") stop(); });

    async function start(url, limit) {
        if (state !== "idle" || location.href !== url ||
            !Number.isSafeInteger(limit) || limit <= 0) return false;
        state = "starting";
        admittedUrl = url;
        try {
            context = new AudioContext({sampleRate: 24000});
            if (context.sampleRate !== 24000 || !context.audioWorklet) throw new Error();
            const module = createURL(new Blob([workletSource], {type: "text/javascript"}));
            try {
                // Invoke resume within the CDP action's activation, before
                // yielding for the asynchronous worklet load.
                await Promise.all([context.audioWorklet.addModule(module), context.resume()]);
            } finally {
                revokeURL(module);
            }
            if (state !== "starting" || context.state !== "running" || location.href !== admittedUrl) {
                throw new Error();
            }
            listen(context, "statechange", () => { if (context.state !== "running") stop(); });
            worklet = new AudioWorkletNode(context, "callperch-pcm", {
                channelCount: 1,
                channelCountMode: "explicit",
                channelInterpretation: "speakers",
                processorOptions: {limit},
            });
            listen(worklet, "processorerror", stop);
            worklet.connect(context.destination);
            worklet.port.onmessage = event => pending?.(event.data);
            state = "running";
            for (const [track, entry] of tracks) attach(track, entry);
            return true;
        } catch {
            stop();
            return false;
        }
    }

    async function read() {
        if (state === "idle") return null;
        if (state !== "running" || context.state !== "running" || location.href !== admittedUrl) {
            stop();
            return null;
        }
        if (pending) return null;
        const batch = await new Promise(resolve => {
            pending = resolve;
            worklet.port.postMessage(null);
        });
        pending = null;
        if (!batch || state !== "running" || context.state !== "running" ||
            location.href !== admittedUrl) return null;
        return {
            cursor: batch.cursor,
            frames: batch.frames.map(([start, buffer]) => [
                start,
                Array.from(new Uint8Array(buffer), byte => byte.toString(16).padStart(2, "0")).join(""),
            ]),
        };
    }
})
