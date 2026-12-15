// Native terminal compatibility for owner-enabled local extensions.
import {stripVTControlCharacters} from "node:util";

const widths = /* SCALAR_WIDTHS */;
const graphemes = new Intl.Segmenter(undefined, {granularity:"grapheme"});
export const CURSOR_MARKER = "\x1b_pi:c\x07";
export const renderFakeCursor = s => "\x1b[7m" + s + "\x1b[27m";
function scalarWidth(n) {
  let lo=0, hi=widths.length;
  while (lo<hi) {
    const mid=(lo+hi)>>>1;
    if (widths[mid][0]<=n) lo=mid+1;
    else hi=mid;
  }
  return widths[lo-1][1];
}
export function visibleWidth(text) {
  const plain=stripVTControlCharacters(String(text).replaceAll(CURSOR_MARKER,""));
  let width=0;
  for (const {segment} of graphemes.segment(plain)) {
    if (segment.includes("\ufe0f") || segment.includes("\u200d") && /\p{Extended_Pictographic}/u.test(segment)
        || /^\p{Regional_Indicator}{2}$/u.test(segment)) { width+=2; continue; }
    for (const ch of segment) width+=scalarWidth(ch.codePointAt(0));
  }
  return width;
}
const aliases = {return:"enter",esc:"escape",space:" "};
let input, chord;
export function recordKey(bytes, key) {input=bytes; chord=key;}
export function matchesKey(bytes, key) {
  const normal = String(key).toLowerCase().split("+").map(x=>aliases[x] ?? x);
  const modifiers=["ctrl","alt","shift","super"];
  const target=[...modifiers.filter(m=>normal.includes(m)), ...normal.filter(k=>!modifiers.includes(k))].join("+");
  if (input===bytes && chord) return chord===target;
  const raw={"\r":"enter","\n":"ctrl+j","\x1b":"escape","\t":"tab","\x7f":"backspace","\b":"backspace",
             "\x1b[A":"up","\x1b[B":"down","\x1b[C":"right","\x1b[D":"left"};
  return (raw[bytes] ?? bytes)===target;
}
export const Key = Object.fromEntries("escape esc enter return tab space backspace delete insert clear home end pageUp pageDown up down left right".split(" ").map(s=>[s,s]));
for (let i=1;i<=12;i++) Key["f"+i]="f"+i;
for (const [name, value] of Object.entries({ctrl:"ctrl",alt:"alt",shift:"shift",super:"super",ctrlShift:"ctrl+shift",ctrlAlt:"ctrl+alt",shiftAlt:"shift+alt"}))
  Key[name]=s=>value+"+"+s;
export class Container {
  children=[];
  addChild(c){this.children.push(c);}
  removeChild(c){const i=this.children.indexOf(c);if(i>=0)this.children.splice(i,1);}
  clear(){this.children=[];}
  invalidate(){for(const c of this.children)c.invalidate?.();}
  render(width){return this.children.flatMap(c=>c.render(width));}
}
export class Spacer {
  constructor(lines=1){this.lines=lines;}
  setLines(n){this.lines=n;}
  invalidate(){}
  render(){return Array(Math.max(0,this.lines)).fill("");}
}
