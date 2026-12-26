// Takes the CodeView debug information out of a static library of COFF objects.
//
// `llvm-objcopy --strip-debug` also drops the symbols of the sections it removes, while `.llvm_addrsig`, which lld
// reads for /OPT:SAFEICF, names symbols by their index: lld then refuses the object, or folds functions whose address
// is taken. Here the symbol table stays as it is, and a debug section stays as an empty one the linker leaves out.

const ARCHIVE = "!<arch>\n";
const MEMBER_HEADER = 60;
const SECTION_HEADER = 40;
const RELOCATION = 10;
const BIGOBJ_CLASS = "c7a1bad1eebaa94baf20faf66aa4dcb8";
const LNK_REMOVE = 0x800;
const LNK_NRELOC_OVFL = 0x1000000;
const UNINITIALIZED = 0x80;

const latin1 = new TextDecoder("latin1");
const encoder = new TextEncoder();
const text = (bytes: Uint8Array, from: number, length: number) => latin1.decode(bytes.subarray(from, from + length));
const viewOf = (bytes: Uint8Array) => new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);

function join(parts: Uint8Array[]): Uint8Array {
  const all = new Uint8Array(parts.reduce((size, part) => size + part.length, 0));
  let at = 0;
  for (const part of parts) {
    all.set(part, at);
    at += part.length;
  }
  return all;
}

/** The object without its debug sections' data; anything but an x64 or arm64 object as it is. */
function stripObject(object: Uint8Array): Uint8Array {
  if (object.length < 56) return object;
  const view = viewOf(object);
  const machine = view.getUint16(0, true);
  const big = machine === 0 && view.getUint16(2, true) === 0xffff && object.subarray(12, 28).toHex() === BIGOBJ_CLASS;
  if (!big && machine !== 0x8664 && machine !== 0xaa64) return object;
  const sections = big ? view.getUint32(44, true) : view.getUint16(2, true);
  const symbolsField = big ? 48 : 8;
  const symbols = view.getUint32(symbolsField, true);
  const table = big ? 56 : 20 + view.getUint16(16, true);

  const head = object.slice(0, table + sections * SECTION_HEADER);
  const headView = viewOf(head);
  const parts: Uint8Array[] = [head];
  let size = head.length;
  const move = (field: number, from: number, length: number) => {
    headView.setUint32(field, length ? size : 0, true);
    parts.push(object.subarray(from, from + length));
    size += length;
  };
  let removed = false;
  for (let at = table; at < head.length; at += SECTION_HEADER) {
    const flags = view.getUint32(at + 36, true);
    // Line numbers are debug information too, of a kind compilers no longer write.
    headView.setUint32(at + 28, 0, true);
    headView.setUint16(at + 34, 0, true);
    if (text(object, at, 7) === ".debug$") {
      removed = true;
      head.set(encoder.encode(".nodebug"), at);
      for (const field of [16, 20, 24]) headView.setUint32(at + field, 0, true);
      headView.setUint16(at + 32, 0, true);
      headView.setUint32(at + 36, (flags & ~LNK_NRELOC_OVFL) | LNK_REMOVE, true);
      continue;
    }
    const data = view.getUint32(at + 20, true);
    if (data && !(flags & UNINITIALIZED)) move(at + 20, data, view.getUint32(at + 16, true));
    const relocations = view.getUint32(at + 24, true);
    let count = view.getUint16(at + 32, true);
    if (flags & LNK_NRELOC_OVFL && count === 0xffff) count = view.getUint32(relocations, true);
    move(at + 24, relocations, count * RELOCATION);
  }
  if (!removed) return object;
  move(symbolsField, symbols, symbols ? object.length - symbols : 0);
  return join(parts);
}

/** The archive with every object stripped and its symbol directories pointing at the moved members. */
export function stripCodeView(archive: Uint8Array): Uint8Array {
  if (text(archive, 0, 8) !== ARCHIVE) throw new Error("not a static library");
  const parts: Uint8Array[] = [archive.subarray(0, 8)];
  const moved = new Map<number, number>();
  const directories: Uint8Array[] = [];
  let size = 8;
  for (let at = 8; at + MEMBER_HEADER <= archive.length;) {
    const length = Number(text(archive, at + 48, 10));
    const name = text(archive, at, 16).trimEnd();
    const content = archive.subarray(at + MEMBER_HEADER, at + MEMBER_HEADER + length);
    const header = archive.slice(at, at + MEMBER_HEADER);
    let body = content;
    if (name === "/") directories.push((body = content.slice()));
    else if (name !== "//") body = stripObject(content);
    header.set(encoder.encode(String(body.length).padEnd(10)), 48);
    moved.set(at, size);
    parts.push(header, body);
    size += MEMBER_HEADER + body.length;
    if (body.length % 2) {
      parts.push(encoder.encode("\n"));
      size++;
    }
    at += MEMBER_HEADER + length + (length % 2);
  }

  // The first directory is big-endian with an offset for each symbol, the second little-endian with one for each member.
  for (const [index, directory] of directories.entries()) {
    const view = viewOf(directory);
    const little = index === 1;
    const count = view.getUint32(0, little);
    for (let at = 4; at < 4 + count * 4; at += 4) {
      const to = moved.get(view.getUint32(at, little));
      if (to === undefined) throw new Error("the library's symbol directory names no member");
      view.setUint32(at, to, little);
    }
  }
  return join(parts);
}
