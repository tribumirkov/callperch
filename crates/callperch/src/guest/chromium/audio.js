(function (path, key, workletSource, teamsPasscode, account) {
    "use strict";
    if (window !== window.top) return;
    const inRoom = () => location.origin + location.pathname === path;
    if (account && !inRoom()) return;
    if (!account && location.href.split("?", 1)[0] !== path) {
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
        !AudioWorkletNode || !window.navigation) return;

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
    let sink;
    let scriptCapture;
    let attached = 0;
    let admittedUrl;

    const controlName = account ? "__callperchAccountAudio" : "__callperchAudio";
    if (Object.hasOwn(window, controlName)) return;

    function detach(entry) {
        if (entry.source) {
            entry.source.disconnect();
            attached--;
        }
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
        if (scriptCapture) scriptCapture.stop();
        sink?.disconnect();
        if (context && context.state !== "closed") context.close().catch(() => {});
    }

    function attach(track, entry) {
        if (!sink || state !== "running" || entry.source || track.muted ||
            track.readyState !== "live") return;
        const stream = new MediaStream([track]);
        const element = createElement("audio");
        entry.element = element;
        element.muted = true;
        element.srcObject = stream;
        entry.source = context.createMediaStreamSource(stream);
        entry.source.connect(sink);
        if (attached++ === 0) scriptCapture?.connected();
        element.play().catch(stop);
    }

    function observe(peer, getReceivers, event) {
        if (state === "stopped" || event.isTrusted !== true || !(event instanceof RTCTrackEvent)) return;
        if (account && !inRoom()) return stop();
        const receiver = eventReceiver.call(event);
        if (!getReceivers.call(peer).includes(receiver)) return;
        const track = receiverTrack.call(receiver);
        if (track.kind !== "audio" || track.readyState !== "live" || tracks.has(track)) return;
        if (tracks.size === 32 ||
            (account && Array.from(tracks.keys()).some(observed => observed.id === track.id))) return stop();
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

    function watch(peer, getReceivers) {
        if (state === "stopped" || peers.has(peer)) return;
        if (peers.size === 32) return stop();
        const entry = {
            receive: event => observe(peer, getReceivers, event),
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
    }

    const constructors = new Map();
    const prototypes = new Set();
    const inPrototypeChain = Function.call.bind(Object.prototype.isPrototypeOf);
    for (const name of account ? ["RTCPeerConnection", "webkitRTCPeerConnection"] : ["RTCPeerConnection"]) {
        const constructor = window[name];
        if (typeof constructor !== "function") continue;
        const prototype = constructor.prototype;
        const getReceivers = prototype.getReceivers;
        if (!constructors.has(constructor)) {
            constructors.set(constructor, new Proxy(constructor, {
                construct(target, args, newTarget) {
                    const peer = Reflect.construct(target, args, newTarget);
                    watch(peer, getReceivers);
                    return peer;
                },
            }));
        }
        window[name] = constructors.get(constructor);
        if (account && !prototypes.has(prototype)) {
            // A prepared tab may already hold a native constructor or a peer.
            // Observe its next negotiation before Chrome dispatches track events.
            const descriptor = Object.getOwnPropertyDescriptor(prototype, "setRemoteDescription");
            if (typeof descriptor?.value === "function") {
                Object.defineProperty(prototype, "setRemoteDescription", {
                    ...descriptor,
                    value: new Proxy(descriptor.value, {
                        apply(target, peer, args) {
                            const result = Reflect.apply(target, peer, args);
                            if (inPrototypeChain(prototype, peer)) watch(peer, getReceivers);
                            return result;
                        },
                    }),
                });
            }
            prototypes.add(prototype);
        }
    }

    listen(window, "pagehide", stop);
    listen(window.navigation, "navigate", () => { if (state !== "idle") stop(); });
    listen(window.navigation, "currententrychange", () => {
        if (state !== "idle" || (account && !inRoom())) stop();
    });

    async function start(url, limit) {
        if (state !== "idle" || location.href !== url || (account && !inRoom()) ||
            !Number.isSafeInteger(limit) || limit <= 0) return false;
        state = "starting";
        admittedUrl = url;
        try {
            context = new AudioContext({sampleRate: 24000});
            if (context.sampleRate !== 24000 || !context.audioWorklet) throw new Error();
            let workletLoaded;
            const module = createURL(new Blob([workletSource], {type: "text/javascript"}));
            try {
                // Invoke resume within the CDP action's activation, before
                // yielding for the asynchronous worklet load.
                const running = context.resume();
                const loading = context.audioWorklet.addModule(module).then(() => true, error => {
                    // Teams' document policy rejects the blob module. Retain its
                    // policy and use the built-in processor in that guest tab.
                    const teamsOrigin = location.origin === "https://teams.microsoft.com" ||
                        (account && location.origin === "https://teams.live.com");
                    if (!teamsOrigin || error.name !== "AbortError") {
                        throw error;
                    }
                    return false;
                });
                [, workletLoaded] = await Promise.all([running, loading]);
            } finally {
                revokeURL(module);
            }
            if (state !== "starting" || context.state !== "running" || location.href !== admittedUrl) {
                throw new Error();
            }
            listen(context, "statechange", () => { if (context.state !== "running") stop(); });
            if (workletLoaded) {
                worklet = new AudioWorkletNode(context, "callperch-pcm", {
                    channelCount: 1,
                    channelCountMode: "explicit",
                    channelInterpretation: "speakers",
                    processorOptions: {limit, waitForSignal: account},
                });
                listen(worklet, "processorerror", stop);
                worklet.port.onmessage = event => pending?.(event.data);
                sink = worklet;
            } else {
                sink = context.createScriptProcessor(256, 1, 1);
                scriptCapture = captureWithScriptProcessor(limit);
            }
            sink.connect(context.destination);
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
        const batch = scriptCapture ? scriptCapture.read() : await readWorklet();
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

    async function readWorklet() {
        if (pending) return null;
        const batch = await new Promise(resolve => {
            pending = resolve;
            worklet.port.postMessage(null);
        });
        pending = null;
        return batch;
    }

    function captureWithScriptProcessor(limit) {
        const size = 256;
        const rate = context.sampleRate;
        let origin;
        let eligibleAt;
        let cursor = 0;
        let frames = [];
        let heardSignal = !account;
        const process = event => {
            if (!event.isTrusted || state !== "running") return;
            const time = event.playbackTime;
            if (origin === undefined) {
                if (!attached || time < eligibleAt) return;
                origin = time;
            }
            // Chromium double-buffers. Round render-clock deltas to the input
            // block size and keep known skips visible in the cursor.
            const start = Math.max(cursor, Math.round((time - origin) * rate / size) * size);
            const count = Math.min(size, limit - start);
            cursor = Math.min(limit, start + size);
            if (count <= 0 || !attached || time < eligibleAt || frames.length === 64) return;
            const channel = event.inputBuffer.getChannelData(0);
            const buffer = new ArrayBuffer(count * 2);
            const pcm = new DataView(buffer);
            let signal = false;
            for (let i = 0; i < count; ++i) {
                if (!Number.isFinite(channel[i])) return;
                const sample = Math.max(-1, Math.min(1, channel[i]));
                const quantized = Math.round(sample * (sample < 0 ? 32768 : 32767));
                // Opus can produce one-count PCM residue for a silent sender.
                signal ||= Math.abs(quantized) > 2;
                pcm.setInt16(i * 2, quantized, true);
            }
            heardSignal ||= signal;
            if (!heardSignal) return;
            frames.push([start, buffer]);
        };
        listen(sink, "audioprocess", process);
        return {
            connected() {
                // Skip buffered input from before the first source connected.
                eligibleAt = context.currentTime + size * 3 / rate;
            },
            stop() {
                unlisten(sink, "audioprocess", process);
                frames = [];
            },
            read() {
                const batch = {cursor, frames};
                frames = [];
                return batch;
            },
        };
    }

    // Only the CDP controller knows the capability. Expose the handle after
    // successful hook registration in the receiver constructor's own realm.
    const control = (capability, action, url, limit) => {
        if (capability !== key) return null;
        if (action === "start") return start(url, limit);
        if (action === "read") return read();
        return null;
    };
    Object.defineProperty(window, controlName, {value: control});
})
