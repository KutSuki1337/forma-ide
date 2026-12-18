#!/usr/bin/env node
/** 文档 with `fake ${token}` and /* text, not nesting */
const café = 0xCA_FEn + 0B1010_0101n + 0o7_7n + 1_000n;
const \u{1D49C} = .5e+2 + 1.25e-2 + 42. + 2e1_2;
const ͺname = 1, 川\u200c = 2, $_ok = 3;
const str = "\"quoted\" // text and /* no comment */";
const line = 'continued \
next';
const tpl = `α \${kept} \`escaped\`
${render({ key: `内${ͺname / 2}` })} tail ${/[}/]/u.source}`;
const tag = String.raw`tagged \unicode is not a scanner error`;
if (café) /[\]/}]+/u.test(str); // this slash follows a control header
const division = account.if(6) / 2;
const ternary = true ? /yes+/i : /no/y;
const option = account?.field ?? null;
const decimalNotChain = account?.3:0;
class Q {
  #field = 10;
  value() { return this.#field; }
}
