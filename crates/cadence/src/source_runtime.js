(() => {
    const EVENT_NAMES = Object.freeze({ request: 'request', inited: 'inited', updateAlert: 'updateAlert' });
    const noop = () => {};
    const scriptInfo = {
        name: globalThis.__lxScriptName || '',
        version: '',
        author: '',
        description: '',
        homepage: '',
        rawScript: '',
        'source-version': '',
    };

    globalThis.console = { log: noop, info: noop, warn: noop, error: noop, debug: noop };
    globalThis.window = globalThis;
    globalThis.self = globalThis;
    globalThis.global = globalThis;

    const B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
    function normalizeEncoding(encoding) {
        return String(encoding || 'utf-8').trim().toLowerCase().replace(/_/g, '-');
    }
    function utf8Encode(text) {
        const out = [];
        for (let i = 0; i < text.length; i++) {
            let code = text.charCodeAt(i);
            if (code >= 0xd800 && code <= 0xdbff && i + 1 < text.length) {
                const low = text.charCodeAt(i + 1);
                if (low >= 0xdc00 && low <= 0xdfff) {
                    code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                    i++;
                }
            }
            if (code < 0x80) out.push(code);
            else if (code < 0x800) out.push(0xc0 | (code >> 6), 0x80 | (code & 0x3f));
            else if (code < 0x10000) out.push(0xe0 | (code >> 12), 0x80 | ((code >> 6) & 0x3f), 0x80 | (code & 0x3f));
            else out.push(0xf0 | (code >> 18), 0x80 | ((code >> 12) & 0x3f), 0x80 | ((code >> 6) & 0x3f), 0x80 | (code & 0x3f));
        }
        return out;
    }
    function utf8Decode(bytes) {
        let out = '';
        for (let i = 0; i < bytes.length;) {
            const a = bytes[i++];
            if (a < 0x80) {
                out += String.fromCharCode(a);
            } else if (a >= 0xc2 && a < 0xe0 && i < bytes.length) {
                const b = bytes[i++];
                if ((b & 0xc0) === 0x80) out += String.fromCharCode(((a & 0x1f) << 6) | (b & 0x3f));
                else out += '\ufffd';
            } else if (a >= 0xe0 && a < 0xf0 && i + 1 < bytes.length) {
                const b = bytes[i++], c = bytes[i++];
                if ((b & 0xc0) === 0x80 && (c & 0xc0) === 0x80) out += String.fromCharCode(((a & 0x0f) << 12) | ((b & 0x3f) << 6) | (c & 0x3f));
                else out += '\ufffd';
            } else if (a >= 0xf0 && a < 0xf5 && i + 2 < bytes.length) {
                const b = bytes[i++], c = bytes[i++], d = bytes[i++];
                if ((b & 0xc0) === 0x80 && (c & 0xc0) === 0x80 && (d & 0xc0) === 0x80) {
                    let code = ((a & 0x07) << 18) | ((b & 0x3f) << 12) | ((c & 0x3f) << 6) | (d & 0x3f);
                    code -= 0x10000;
                    out += String.fromCharCode(0xd800 + (code >> 10), 0xdc00 + (code & 0x3ff));
                } else out += '\ufffd';
            } else out += '\ufffd';
        }
        return out;
    }
    function hexEncode(bytes) {
        let out = '';
        for (let i = 0; i < bytes.length; i++) out += (bytes[i] & 0xff).toString(16).padStart(2, '0');
        return out;
    }
    function hexDecode(text) {
        let value = String(text).trim();
        if (value.length % 2 !== 0 || !/^[0-9a-f]*$/i.test(value)) throw new Error('无效的十六进制数据');
        const out = [];
        for (let i = 0; i < value.length; i += 2) out.push(parseInt(value.slice(i, i + 2), 16));
        return out;
    }
    function base64Encode(bytes) {
        let out = '';
        for (let i = 0; i < bytes.length; i += 3) {
            const a = bytes[i] & 0xff;
            const b = i + 1 < bytes.length ? bytes[i + 1] & 0xff : 0;
            const c = i + 2 < bytes.length ? bytes[i + 2] & 0xff : 0;
            const n = (a << 16) | (b << 8) | c;
            out += B64[(n >> 18) & 63] + B64[(n >> 12) & 63];
            out += i + 1 < bytes.length ? B64[(n >> 6) & 63] : '=';
            out += i + 2 < bytes.length ? B64[n & 63] : '=';
        }
        return out;
    }
    function base64Decode(text) {
        let value = String(text).trim().replace(/-/g, '+').replace(/_/g, '/');
        if (value.length % 4 === 1) throw new Error('无效的 base64 数据');
        while (value.length % 4 !== 0) value += '=';
        const out = [];
        for (let i = 0; i < value.length; i += 4) {
            const a = B64.indexOf(value[i]), b = B64.indexOf(value[i + 1]);
            const c = value[i + 2] === '=' ? -1 : B64.indexOf(value[i + 2]);
            const d = value[i + 3] === '=' ? -1 : B64.indexOf(value[i + 3]);
            if (a < 0 || b < 0 || c < -1 || d < -1) throw new Error('无效的 base64 数据');
            const n = (a << 18) | (b << 12) | ((c < 0 ? 0 : c) << 6) | (d < 0 ? 0 : d);
            out.push((n >> 16) & 0xff);
            if (c >= 0) out.push((n >> 8) & 0xff);
            if (d >= 0) out.push(n & 0xff);
        }
        return out;
    }
    function toBytes(value) {
        if (value instanceof Uint8Array) return Array.prototype.slice.call(value);
        if (value instanceof ArrayBuffer) return Array.prototype.slice.call(new Uint8Array(value));
        if (value && ArrayBuffer.isView(value)) {
            return Array.prototype.slice.call(new Uint8Array(value.buffer, value.byteOffset, value.byteLength));
        }
        if (Array.isArray(value)) return value.map(item => Number(item) & 0xff);
        if (typeof value === 'string') return utf8Encode(value);
        if (value === null || value === undefined) return [];
        throw new TypeError('不支持的二进制数据');
    }
    function makeBytes(list) {
        const bytes = new Uint8Array(list);
        try {
            Object.defineProperty(bytes, 'toString', {
                value: function (encoding, start, end) {
                    const from = start === undefined ? 0 : Math.max(0, Number(start) || 0);
                    const to = end === undefined ? bytes.length : Math.min(bytes.length, Math.max(0, Number(end) || 0));
                    return bufToString(bytes.subarray(from, to), encoding);
                },
            });
        } catch (_) {}
        return bytes;
    }
    function bufferFrom(input, encoding) {
        if (typeof input === 'string') {
            const enc = normalizeEncoding(encoding);
            if (enc === 'utf-8' || enc === 'utf8') return makeBytes(utf8Encode(input));
            if (enc === 'hex') return makeBytes(hexDecode(input));
            if (enc === 'base64' || enc === 'base64url') return makeBytes(base64Decode(input));
            if (enc === 'latin1' || enc === 'binary' || enc === 'ascii') {
                const out = [];
                for (let i = 0; i < input.length; i++) out.push(input.charCodeAt(i) & 0xff);
                return makeBytes(out);
            }
            if (enc === 'ucs2' || enc === 'ucs-2' || enc === 'utf16le' || enc === 'utf-16le') {
                const out = [];
                for (let i = 0; i < input.length; i++) {
                    const code = input.charCodeAt(i);
                    out.push(code & 0xff, (code >> 8) & 0xff);
                }
                return makeBytes(out);
            }
            throw new Error('不支持的编码: ' + encoding);
        }
        return makeBytes(toBytes(input));
    }
    function bufToString(input, format) {
        const bytes = toBytes(input);
        const enc = normalizeEncoding(format);
        if (enc === 'utf-8' || enc === 'utf8') return utf8Decode(bytes);
        if (enc === 'hex') return hexEncode(bytes);
        if (enc === 'base64') return base64Encode(bytes);
        if (enc === 'base64url') return base64Encode(bytes).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/g, '');
        if (enc === 'latin1' || enc === 'binary' || enc === 'ascii') {
            let out = '';
            for (let i = 0; i < bytes.length; i++) out += String.fromCharCode(bytes[i]);
            return out;
        }
        throw new Error('不支持的编码: ' + format);
    }
    const buffer = {
        from: bufferFrom,
        bufToString: bufToString,
        isBuffer: value => value instanceof Uint8Array,
    };
    globalThis.btoa = text => {
        const bytes = [];
        const value = String(text);
        for (let i = 0; i < value.length; i++) bytes.push(value.charCodeAt(i) & 0xff);
        return base64Encode(bytes);
    };
    globalThis.atob = text => {
        const bytes = base64Decode(text);
        let out = '';
        for (let i = 0; i < bytes.length; i++) out += String.fromCharCode(bytes[i]);
        return out;
    };

    const crypto = {
        md5(input) {
            const bytes = typeof input === 'string' ? utf8Encode(input) : toBytes(input);
            return globalThis.__lxMd5(hexEncode(bytes));
        },
        aesEncrypt(data, mode, key, iv) {
            const ivHex = iv === null || iv === undefined || iv === '' ? '' : hexEncode(toBytes(iv));
            return makeBytes(hexDecode(globalThis.__lxAesEncrypt(
                String(mode || '').toLowerCase(),
                hexEncode(toBytes(data)),
                hexEncode(toBytes(key)),
                ivHex,
            )));
        },
        aesDecrypt(data, mode, key, iv) {
            const ivHex = iv === null || iv === undefined || iv === '' ? '' : hexEncode(toBytes(iv));
            return makeBytes(hexDecode(globalThis.__lxAesDecrypt(
                String(mode || '').toLowerCase(),
                hexEncode(toBytes(data)),
                hexEncode(toBytes(key)),
                ivHex,
            )));
        },
        randomBytes(size) {
            const count = Number(size);
            if (!Number.isInteger(count) || count < 0 || count > 65536) throw new Error('随机字节长度无效');
            return makeBytes(hexDecode(globalThis.__lxRandomBytes(count)));
        },
        rsaEncrypt() {
            throw new Error('当前播放器不支持 rsaEncrypt');
        },
    };

    const timers = new Map();
    let nextTimerId = 0;
    function scheduleTimer(callback, delay, args, repeat) {
        const id = ++nextTimerId;
        const state = { cancelled: false };
        timers.set(id, state);
        const wait = Math.max(0, Number(delay) || 0);
        const tick = () => {
            if (state.cancelled) return;
            globalThis.__lxSleep(wait).then(() => {
                if (state.cancelled) return;
                if (!repeat) timers.delete(id);
                if (typeof callback === 'function') {
                    try {
                        callback.apply(undefined, args);
                    } catch (_) {}
                }
                if (repeat) tick();
            });
        };
        tick();
        return id;
    }
    function clearTimer(id) {
        const state = timers.get(Number(id));
        if (state) {
            state.cancelled = true;
            timers.delete(Number(id));
        }
    }
    globalThis.setTimeout = (callback, delay, ...args) => scheduleTimer(callback, delay, args, false);
    globalThis.clearTimeout = clearTimer;
    globalThis.setInterval = (callback, delay, ...args) => scheduleTimer(callback, delay, args, true);
    globalThis.clearInterval = clearTimer;

    let handler;
    let declaration;
    globalThis.lx = {
        EVENT_NAMES,
        env: 'desktop',
        version: '2.0.0',
        currentScriptInfo: scriptInfo,
        on(event, callback) {
            if (event === EVENT_NAMES.request && typeof callback === 'function') handler = callback;
        },
        send(event, payload) {
            if (event === EVENT_NAMES.inited && payload && payload.status !== false && payload.sources) {
                declaration = JSON.stringify(payload.sources);
            }
        },
        request(url, options, callback) {
            const done = typeof options === 'function' ? options : callback;
            const requestOptions = typeof options === 'function' ? {} : (options || {});
            let active = true;
            let abort = null;
            const finish = (error, response, body) => {
                if (!active) return;
                active = false;
                if (typeof done === 'function') done(error, response, body);
            };
            let raw;
            try {
                raw = globalThis.__lxRequest(String(url), JSON.stringify(requestOptions));
            } catch (error) {
                Promise.resolve().then(() => finish(error instanceof Error ? error : new Error(String(error))));
                return () => { active = false; };
            }
            abort = () => {
                if (!active) return;
                active = false;
                try { raw.abort(); } catch (_) {}
            };
            raw.promise.then(text => {
                if (!active) return;
                let data;
                try {
                    data = JSON.parse(text);
                } catch (_) {
                    finish(new Error('宿主响应解析失败'));
                    return;
                }
                if (data && data.error) {
                    finish(new Error(String(data.error)));
                    return;
                }
                const response = {
                    statusCode: data.statusCode,
                    statusMessage: data.statusMessage || '',
                    headers: data.headers || {},
                    body: data.body,
                };
                finish(null, response, data.body);
            }).catch(error => {
                finish(error instanceof Error ? error : new Error(String(error)));
            });
            return abort;
        },
        utils: { buffer, crypto },
    };

    globalThis.__lxPlaybackDeclaration = () => {
        if (!handler || !declaration) throw new Error('缺少 request 处理器或 inited 声明');
        return declaration;
    };
    globalThis.__lxFetch = (source, quality, musicInfoJson) => Promise.resolve().then(() => {
        if (!handler) throw new Error('脚本未注册 request 处理器');
        const info = { type: quality, musicInfo: JSON.parse(musicInfoJson) };
        return handler({ action: 'musicUrl', source, info });
    }).then(url => {
        if (typeof url !== 'string' || !url.trim()) throw new Error('脚本未返回有效播放链接');
        return JSON.stringify({ url: url.trim() });
    }).catch(error => JSON.stringify({
        error: String(error && error.message ? error.message : error),
    }));
})()
