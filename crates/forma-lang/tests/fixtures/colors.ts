/** 型: ordinary TypeScript tokens, no parser/type checker. */
interface Pair<T> { readonly key: T }
type Item<T> = T extends Pair<infer U> ? U : never;
const набор = { value: 0b0011_0011n } satisfies { value: bigint };
const π: Pair<number> = { key: 12.34e-5 };
const tag = `значение ${π?.key ?? 0} / ${"猫🙂"}`;
const quantity = π.key! / 2;
function keep<T extends object>(value: T): T { return value; }
class Model {
  private key: string = "line\n\u{1f642}";
  visible(): string { return this.key; }
}
const assert = π as Pair<number>;
const parts: Array<Array<string>> = [];
