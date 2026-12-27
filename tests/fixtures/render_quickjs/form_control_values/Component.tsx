// `value` and `defaultValue` on the two controls that have no such attribute
// (`runtime::form_controls`), beside an `<input>`, which does.
//
//   note    — text that has to be escaped, and opens with the line break the
//             HTML parser would drop
//   kind    — an option chosen by its `value`, one that only has text, and the
//             empty choice, whose `value=""` must be written
//   several — a list of values
export default function FormControlValues() {
  const note = "\n<b> & \"two\"";
  const kinds = ["tea", "salt & <pepper>", "x"];
  return (
    <form>
      <input name="title" defaultValue="a title" />
      <textarea name="note" rows={3} defaultValue={note} />
      <textarea name="both" value="shown" defaultValue="not shown" />
      <textarea name="empty" />
      <select name="kind" value="salt & <pepper>">
        <option value="">Pick one</option>
        {kinds.map((kind) => (
          <option key={kind} value={kind}>
            {kind}
          </option>
        ))}
      </select>
      <select name="none" defaultValue="">
        <option value="">Pick one</option>
        <option>tea</option>
      </select>
      <select name="several" multiple defaultValue={["tea", "x"]}>
        <option>tea</option>
        <optgroup label="more">
          <option value="x">X</option>
          <option value="y">Y</option>
        </optgroup>
      </select>
      <img src="/line.png" alt="" />
    </form>
  );
}
