// Run in the page's main world: an isolated world cannot see page adapters.
// Never print exceptions, source objects, arguments, or unfiltered results.
(async function ({op, index, input, confirmed, key, timeout, limit, registry, generation, origin}) {
    const markers = ['agent_hidden', 'agent_confirm', 'agent_secret'];
    const marked = (value, marker) => value != null && typeof value === 'object' &&
        Object.hasOwn(value, marker) && value[marker] !== false;
    const hasMarker = (value, marker, depth = 0) => {
        if (value === null || typeof value !== 'object') return false;
        if (depth > 64) throw new Error();
        return marked(value, marker) || Object.values(value).some(v => hasMarker(v, marker, depth + 1));
    };
    const fields = tool => [tool, tool.annotations, tool.inputSchema, tool.outputSchema];
    const has = (tool, marker) => fields(tool).some(v => marked(v, marker));
    // In native WebIDL, unknown annotation members are dropped. Schema
    // extensions survive. A secret-bearing schema is not advertised verbatim.
    const secret = tool => has(tool, 'agent_secret') ||
        hasMarker(tool.inputSchema, 'agent_secret') || hasMarker(tool.outputSchema, 'agent_secret');
    const hidden = tool => has(tool, 'agent_hidden') ||
        hasMarker(tool.inputSchema, 'agent_hidden') || hasMarker(tool.outputSchema, 'agent_hidden');
    const requiresConfirmation = tool => has(tool, 'agent_confirm') || hasMarker(tool.inputSchema, 'agent_confirm') || hasMarker(tool.outputSchema, 'agent_confirm');
    const describe = tool => {
        const annotations = {};
        for (const hint of ['readOnlyHint', 'idempotentHint', 'destructiveHint', 'untrustedContentHint', 'consequentialHint', 'debugging']) {
            if (typeof tool.annotations?.[hint] === 'boolean') annotations[hint] = tool.annotations[hint];
        }
        if (requiresConfirmation(tool)) annotations.agent_confirm = true;
        if (secret(tool)) annotations.agent_secret = true;
        return {
            name: tool.name, description: secret(tool) ? '' : tool.description,
            inputSchema: secret(tool) ? null : sanitize(tool.inputSchema ?? null),
            annotations,
        };
    };
    const sanitize = (value, depth = 0) => {
        if (value === null || typeof value !== 'object') return value;
        if (depth > 64) throw new Error();
        if (marked(value, 'agent_hidden')) return undefined;
        if (marked(value, 'agent_secret')) return '[redacted]';
        // Semantic automation nodes declare a redacted value with `secret`.
        // Keep the opaque ref usable for writes, but discard other payload.
        if (Object.hasOwn(value, 'secret') && value.secret !== false) {
            return {secret: true, value: '[redacted]', ...(typeof value.ref === 'string' ? {ref: value.ref} : {})};
        }
        if (Array.isArray(value)) return value.map(v => sanitize(v, depth + 1)).filter(v => v !== undefined);
        return Object.fromEntries(Object.entries(value).flatMap(([k, v]) => {
            if (markers.includes(k)) return [];
            const clean = sanitize(v, depth + 1);
            return clean === undefined ? [] : [[k, clean]];
        }));
    };

    const controller = new AbortController();
    const signal = controller.signal;
    // Only a random invocation-scoped abort closure is published; arguments
    // and results are never stored on the global object.
    const abort = () => controller.abort();
    Object.defineProperty(globalThis, key, {value: abort, configurable: true});
    const timer = setTimeout(() => controller.abort(new DOMException('Deadline', 'TimeoutError')), timeout);
    const stopped = new Promise(resolve => signal.addEventListener('abort', () => {
        resolve({status: signal.reason?.name === 'TimeoutError' ? 'timeout' : 'cancelled'});
    }, {once: true}));
    const consumer = owner => {
        const context = owner.modelContext;
        const getTools = context?.getTools;
        const executeTool = context?.executeTool;
        if (typeof getTools === 'function' && typeof executeTool === 'function') {
            return {owner, context, getTools, executeTool};
        }
    };
    // Native getTools may include same-origin child frames. Never request
    // other origins, and compare the top-level source against the CDP origin,
    // not the page-overridable globalThis.origin. Older Chromium uses window.
    const local = (tool, owner) => {
        const hasSource = 'source' in tool;
        const hasWindow = 'window' in tool;
        // Only the legacy navigator adapter may omit provenance altogether.
        if (!hasSource && !hasWindow && !('origin' in tool)) return owner === navigator;
        return (hasSource ? tool.source : tool.window) === globalThis && tool.origin === origin;
    };
    const run = async () => {
        if (op === 'list') {
            // Preserve a complete legacy hook. Fall back only on missing
            // capabilities, never on a refusal, exception, or empty tool set.
            const selected = consumer(navigator) ?? consumer(document);
            if (!selected) return {status: 'ok', value: []};
            const {owner, context, getTools} = selected;
            // A reported registry change invalidates this discovery, even
            // if a replacement uses the same name.
            globalThis[registry]?.clear();
            const binding = {...selected, generation, tools: [], changed: false, clear: null};
            const changed = () => { binding.changed = true; };
            const clear = () => {
                context.removeEventListener?.('toolchange', changed);
                removeEventListener('pagehide', clear);
                delete globalThis[registry];
            };
            binding.clear = clear;
            context.addEventListener?.('toolchange', changed);
            addEventListener('pagehide', clear, {once: true});
            Object.defineProperty(globalThis, registry, {value: binding, configurable: true});
            const tools = (await getTools.call(context)).filter(tool => local(tool, owner) && !hidden(tool));
            signal.throwIfAborted();
            if (binding.changed) return {status: 'stale'};
            binding.tools = tools;
            return {status: 'ok', value: tools.map(describe)};
        }
        const binding = globalThis[registry];
        if (binding?.generation !== generation) return {status: 'stale'};
        const {owner, context, getTools, executeTool, tools} = binding;
        const currentConsumer = () => !binding.changed && owner.modelContext === context &&
            context.getTools === getTools && context.executeTool === executeTool;
        if (!currentConsumer()) return {status: 'stale'};
        // Keep the actual Tool descriptor so the native API rejects a removed
        // or replaced registration even when another tool reuses its name.
        const tool = tools[index];
        if (!tool || !local(tool, owner) || hidden(tool)) return {status: 'not_found'};
        // Browser versions differ in the exception for a removed registration.
        // Check presence, but never dispatch a fresh descriptor by name.
        const current = await getTools.call(context);
        signal.throwIfAborted();
        if (!currentConsumer()) return {status: 'stale'};
        if (!current.some(t => t.name === tool.name && local(t, owner)) ||
            !local(tool, owner) || hidden(tool)) return {status: 'not_found'};
        if (secret(tool) || markers.some(marker => hasMarker(input, marker))) return {status: 'refused'};
        if (requiresConfirmation(tool) && confirmed !== true) {
            // No caller-supplied values or keys go back to the approval channel.
            const properties = tool.inputSchema?.properties ?? {};
            const args = Object.fromEntries(Object.keys(properties)
                .filter(k => Object.hasOwn(input, k)).map(k => [k, '[redacted]']));
            return {status: 'confirmation_required', tool: {
                name: tool.name, description: tool.description, arguments: args,
            }};
        }
        signal.throwIfAborted();
        let result = await executeTool.call(context, tool, input, {signal});
        signal.throwIfAborted();
        // Native WebMCP serializes objects to a string; adapters may return
        // the object directly. Unstructured string results remain strings.
        if (typeof result === 'string') {
            if (result.length > limit) return {status: 'too_large'};
            try {
                const parsed = JSON.parse(result);
                if (parsed !== null && typeof parsed === 'object') result = parsed;
            } catch { /* plain text */ }
        }
        return {status: 'ok', value: sanitize(result) ?? null};
    };
    try {
        const reply = JSON.stringify(await Promise.race([stopped, run()]));
        if (reply.length <= limit && new TextEncoder().encode(reply).length <= limit) return reply;
        return '{"status":"too_large"}';
    } catch (error) {
        let status;
        switch (error?.name) {
            case 'NotAllowedError': case 'SecurityError': status = 'refused'; break;
            case 'NotFoundError': status = 'not_found'; break;
            case 'InvalidStateError': status = 'stale'; break;
            default: status = 'failed';
        }
        return JSON.stringify({status});
    } finally {
        clearTimeout(timer);
        delete globalThis[key];
    }
})
