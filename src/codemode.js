// The OS sandbox is the security boundary. Pass only JSON strings across VM contexts.
const vm = require('node:vm');
const readline = require('node:readline');
function bootstrap(catalog) {
    const pending = [], output = [];
    let finished = false, failure;
    const enqueue = request => new Promise((resolve, reject) => {
        pending.push({request, resolve, reject});
    });
    const text = value => {
        if (value !== undefined) output.push(typeof value === 'string' ? value : JSON.stringify(value));
    };
    const tools = Object.create(null);
    for (const {name} of catalog) {
        tools[name] = (args = {}) => enqueue({name, args});
    }
    Object.assign(globalThis, {
        ALL_TOOLS: catalog, tools, text,
        describeTool: name => catalog.find(t => t.name === name),
        searchTools: query => enqueue({search: query}),
        console: {log: (...args) => args.forEach(text)},
    });
    let active;
    return {
        run(fn) {
            fn().then(text).catch(e => { failure = String(e); }).finally(() => { finished = true; });
        },
        answer(reply) {
            if ('error' in reply) active.reject(new Error(reply.error));
            else active.resolve(reply.value);
        },
        next() {
            if (finished) return JSON.stringify({done: true, output: output.join('\n'), error: failure});
            active = pending.shift();
            if (!active) throw Error('Script stalled with an unresolved promise');
            return JSON.stringify(active.request);
        }
    };
}
(async () => {
    const lines = readline.createInterface({input: process.stdin, crlfDelay: Infinity});
    const ctx = vm.createContext(Object.create(null), {
        codeGeneration: {strings: false, wasm: false}, microtaskMode: 'afterEvaluate'
    });
    let first = true;
    for await (const line of lines) {
        if (first) {
            first = false;
            const {catalog, code} = JSON.parse(line);
            vm.runInContext('const bridge = (' + bootstrap.toString() + ')(JSON.parse(' +
                JSON.stringify(JSON.stringify(catalog)) + '))', ctx);
            vm.runInContext('bridge.run(async () => {\n' + code + '\n})', ctx);
        } else {
            vm.runInContext('bridge.answer(JSON.parse(' + JSON.stringify(line) + '))', ctx);
        }
        const frame = vm.runInContext('bridge.next()', ctx);
        if (typeof frame !== 'string') throw Error('Invalid script output');
        process.stdout.write(frame + '\n');
        if (JSON.parse(frame).done) break;
    }
})().catch(e => process.stdout.write(JSON.stringify({done: true, error: String(e)}) + '\n'));
