// Build a fresh, static-only /weeb-3/ Pages artifact. Never copy static/ wholesale.
import {createHash} from 'node:crypto';
import {readFile, mkdir, writeFile, lstat} from 'node:fs/promises';
import {join, resolve, dirname} from 'node:path';
import {fileURLToPath} from 'node:url';

const repo = fileURLToPath(new URL('../',import.meta.url));
const [bindings, output, config] = process.argv.slice(2);
// Distribution repository: https://github.com/weeb-3-model-A/weeb-3
const origin = 'https://weeb-3-model-a.github.io';
if (!bindings || !output || !config) throw Error('Expected bindings directory, new output directory and pins.json or --unbound');
const files = new Map();
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
async function local(base,name) {
    let path = resolve(base);
    for (const part of name.split('/')) {
        path = join(path,part);
        if ((await lstat(path)).isSymbolicLink()) throw Error('Unexpected link '+path);
    }
    return readFile(path);
}
const wasm = await local(bindings,'weeb_3_bg.wasm');
if (!wasm.includes(origin) || !wasm.includes('/weeb-3/vendor/weeb3_secure_vault.js'))
    throw Error('Release viewer bindings required');
if (config !== '--unbound') {
    const raw = (await readFile(config,'utf8')).trim();
    const pins = JSON.parse(raw);
    if (!wasm.includes(raw) || pins.origin !== origin ||
        Object.keys(pins.apps).sort().join() !== 'moderator,publisher,search') throw Error('Wrong embedded release');
    const roots = new Set();
    for (const {root,assets} of Object.values(pins.apps)) {
        if (!/^[0-9a-f]{64}$/.test(root) || roots.has(root) ||
            assets.map(a=>a[0]).join() !== 'index.html,MODERATION_GUIDELINES.md' ||
            !assets.every(([,size,digest])=>Number.isSafeInteger(size) && size>0 && size<=8388608 && /^[0-9a-f]{64}$/.test(digest)))
            throw Error('Invalid release pins');
        roots.add(root);
    }
}
const source = join(repo,'static');
let html = (await local(source,'index.html')).toString();
function replaceOnce(before,after) {
    if (html.split(before).length !== 2) throw Error('Unexpected viewer template');
    html = html.replace(before,after);
}
replaceOnce('const MODEL_A_ORIGIN = "https://localhost:8080"', 'const MODEL_A_ORIGIN = "' + origin + '"');
replaceOnce('https://cdn.jsdelivr.net/npm/hls.js@1.6.8/dist/hls.mjs','/weeb-3/vendor/hls.mjs');
if (!html.includes('script.integrity = "sha384-TPz0vrfmtykzdPg1kMGIou2Ck0aet12qd7MJWFP1KSXNqTjJCrb5vNxsX4NNsxNh"') ||
    !html.includes('https://github.com/lat-murmeldjur/weeb-3')) throw Error('Missing runtime integrity or attribution');
files.set('index.html',Buffer.from(html));
files.set('.nojekyll',Buffer.alloc(0));
files.set('LICENSE',await local(repo,'LICENSE'));
for (const file of ['404.html','service.js','worker.js']) files.set(file,await local(source,file));
files.set('weeb_3_bg.wasm',wasm);
const js = await local(bindings,'weeb_3.js');
files.set('weeb_3.js',js);
const required = new Set(['inline0.js','src/moderator_host.js','static/hls_loader.js']);
for (const [,name,tail] of js.toString().matchAll(/^import .*? from ['"]\.\/(snippets\/[\w-]+\/(.+?))['"];/gm)) {
    if (!required.delete(tail)) throw Error('Unexpected runtime snippet '+name);
    const bytes = await local(bindings,name);
    if (tail !== 'inline0.js' && !bytes.equals(await local(repo,tail))) throw Error('Stale bindings for '+tail);
    files.set(name,bytes);
}
if (required.size) throw Error('Missing viewer snippets');

// Verify bytes before adding them to the output. No network dependencies at
// build time when a verified local cache is supplied. Never run vendor code here.
const vault = 'https://weeb-3-secure.github.io/vault/';
const hls = 'https://cdn.jsdelivr.net/npm/hls.js@1.6.8/';
const dependencies = [
    ['hls.mjs',hls+'dist/hls.mjs','07ff339cfb1638fcfdba140c98f1de8561968c940fb2d562ce7cea750982b099'],
    ['HLS-LICENSE.txt',hls+'LICENSE','ca8773cf798c7ed997d4dd7c8e23c348699f8d5b7462636694cc14de6cda12db'],
    ['Apache-2.0.txt','https://www.apache.org/licenses/LICENSE-2.0.txt','cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30'],
    ['weeb3_secure_vault.js',vault+'weeb3_secure_vault.js','e8fe756c87064f2f9c6677e26a147815dbe4adb2054c70d55ec770b2b7a3f00e'],
    ['weeb3_secure_vault_bg.wasm',vault+'weeb3_secure_vault_bg.wasm','86bbd568d5c989937e553f245e10026c763dfd9230ac0b9b6e1b7b87ad174bed'],
    ['VAULT-LICENSE.txt','https://raw.githubusercontent.com/weeb-3-secure/vault/main/LICENSE','de72414daec725b25eda1be1d487c85c0530514d8d63aef6b034da502b92526f'],
];
for (const [name,url,pin] of dependencies) {
    let bytes;
    if (process.env.WEEB3_VENDOR_DIR) bytes = await local(process.env.WEEB3_VENDOR_DIR,name);
    else {
        const response = await fetch(url,{redirect:'error',signal:AbortSignal.timeout(30000)});
        if (!response.ok) throw Error('Download failed for '+name);
        bytes = Buffer.from(await response.arrayBuffer());
    }
    if (sha(bytes)!==pin) throw Error('Unexpected dependency bytes for '+name);
    files.set('vendor/'+name,bytes);
}
const manifest = {origin,base:'/weeb-3/',release:config==='--unbound'?null:JSON.parse((await readFile(config,'utf8'))),
    files:Object.fromEntries([...files].map(([name,bytes])=>[name,sha(bytes)]))};
await mkdir(output);
for (const [name,bytes] of files) {
    const path = join(output,name);
    await mkdir(dirname(path),{recursive:true});
    await writeFile(path,bytes,{flag:'wx'});
}
await writeFile(join(output,'runtime-manifest.json'),JSON.stringify(manifest,null,2)+'\n',{flag:'wx'});
console.log(config==='--unbound'?'Local unbound viewer only':'Pinned release viewer',files.size,'allowlisted files plus manifest');
