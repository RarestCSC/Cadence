(() => {
    const EVENT_NAMES = Object.freeze({ request: 'request', inited: 'inited', updateAlert: 'updateAlert' });
    const stringify = JSON.stringify;
    let handler;
    let declaration;
    const noop = () => {};
    globalThis.console = { log: noop, info: noop, warn: noop, error: noop, debug: noop };
    globalThis.setTimeout = () => 0;
    globalThis.clearTimeout = noop;
    globalThis.lx = {
        EVENT_NAMES,
        env: 'desktop',
        version: '2.0.0',
        on(event, callback) {
            if (event === EVENT_NAMES.request && typeof callback === 'function') handler = callback;
        },
        send(event, payload) {
            if (event === EVENT_NAMES.inited && payload?.status !== false && payload?.sources) {
                declaration = stringify(payload.sources);
            }
        },
        request(_url, options, callback) {
            const done = typeof options === 'function' ? options : callback;
            let cancelled = false;
            Promise.resolve().then(() => {
                if (!cancelled) done?.(new Error('音源脚本检查模式不提供网络访问'));
            });
            return () => { cancelled = true; };
        },
    };
    return () => {
        if (!handler || !declaration) throw new Error('缺少 request 处理器或 inited 声明');
        return declaration;
    };
})()
