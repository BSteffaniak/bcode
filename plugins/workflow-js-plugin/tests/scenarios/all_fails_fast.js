export default async function (wf) {
  try {
    await wf.all([wf.step("conformance.fail", "x"), wf.step("conformance.gate", "slow")]);
    return "unreachable";
  } catch (error) {
    return error.code;
  }
}
