export default async function (wf) {
  const branch = async (n) => {
    const value = await wf.step("conformance.gate", `g${n}`);
    const options = wf.input.keyed ? { key: `echo${n}` } : {};
    const at = wf.now(wf.input.keyed ? { key: `at${n}` } : undefined);
    return { value: await wf.step("conformance.echo", value, options), at };
  };
  return await Promise.all([branch(1), branch(2)]);
}
