#!/usr/bin/env node
/**
 * Generates the W20 MIME fixture corpus.
 *
 * The expected `Content-Type` values live in `expected.json` next to the
 * fixtures and were captured with the Go oracle
 * (`github.com/gabriel-vasile/mimetype v1.4.16`, the library PocketBase
 * v0.42.3 stores upload types from) — this script only writes the bytes, so it
 * never needs the Go toolchain in CI.
 *
 * Usage:
 *   node tools/compat/gen-mime-fixtures.mjs [outputDir]
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const out =
  process.argv[2] ??
  fileURLToPath(new URL('../../crates/ferrobase-files/tests/fixtures/mime', import.meta.url));
fs.mkdirSync(out, { recursive: true });

const ascii = (s) => Buffer.from(s, 'latin1');
const pad = (buf, n) => { const b = Buffer.from(buf); if (b.length < n) return Buffer.concat([b, Buffer.alloc(n - b.length)]); return b; };

// Minimal OLE2/CDF compound file with the given root-storage CLSID and an
// optional single root-storage child stream (used for the section-name checks).
function ole(clsid, childName) {
  const header = Buffer.alloc(512);
  Buffer.from([0xd0,0xcf,0x11,0xe0,0xa1,0xb1,0x1a,0xe1]).copy(header, 0);
  header.writeUInt16LE(0x003e, 24);
  header.writeUInt16LE(0x0003, 26);
  header.writeUInt16LE(0xfffe, 28);
  header.writeUInt16LE(9, 30);      // 512-byte sectors
  header.writeUInt16LE(6, 32);      // 64-byte mini sectors
  header.writeUInt32LE(0, 40);      // directory sectors (v3)
  header.writeUInt32LE(1, 44);      // FAT sectors
  header.writeUInt32LE(1, 48);      // first directory sector
  header.writeUInt32LE(4096, 56);   // mini stream cutoff
  header.writeUInt32LE(0xfffffffe, 60);
  header.writeUInt32LE(0, 64);
  header.writeUInt32LE(0xfffffffe, 68);
  header.writeUInt32LE(0, 72);
  header.writeUInt32LE(0, 76);      // DIFAT[0] = FAT sector 0
  header.fill(0xff, 80, 512);
  const fat = Buffer.alloc(512, 0xff);
  fat.writeUInt32LE(0xfffffffd, 0); // sector 0 is the FAT
  fat.writeUInt32LE(0xfffffffe, 4); // sector 1 is the directory, end of chain
  const dir = Buffer.alloc(512);
  const root = dir;
  const name = Buffer.from('Root Entry\0', 'utf16le');
  name.copy(root, 0);
  root.writeUInt16LE(name.length - 2, 64); // name length in bytes, without NUL
  root[66] = 5;                            // root storage
  root[67] = 1;
  root.writeUInt32LE(0xffffffff, 68);
  root.writeUInt32LE(0xffffffff, 72);
  root.writeUInt32LE(childName ? 1 : 0xffffffff, 76);
  Buffer.from(clsid).copy(root, 80);
  root.writeUInt32LE(0xfffffffe, 116);
  root.writeUInt32LE(0, 120);
  if (childName) {
    const child = dir.subarray(128, 256);
    const childUtf16 = Buffer.from(`${childName}\0`, 'utf16le');
    childUtf16.copy(child, 0);
    child.writeUInt16LE(childUtf16.length - 2, 64);
    child[66] = 2; // user stream
    child[67] = 1;
    child.writeUInt32LE(0xffffffff, 68);
    child.writeUInt32LE(0xffffffff, 72);
    child.writeUInt32LE(0xffffffff, 76);
    child.writeUInt32LE(0xfffffffe, 116);
    child.writeUInt32LE(0, 120);
  }
  return Buffer.concat([header, fat, dir]);
}

const byId = {
  // ZIP + OpenDocument/OpenRaster signature at offset 30.
  'openraster.ora': (() => {
    const name = Buffer.from('mimetype');
    const head = Buffer.alloc(30);
    Buffer.from('PK\x03\x04', 'latin1').copy(head, 0);
    head.writeUInt16LE(0, 8);   // stored (no compression)
    head.writeUInt16LE(1, 10);  // non-zero CRC-ish
    head.writeUInt16LE(name.length, 26);
    head.writeUInt16LE(0, 28);
    return Buffer.concat([head, name, ascii('image/openraster'), Buffer.alloc(32)]);
  })(),
  'cr2.cr2': (() => {
    const b = Buffer.alloc(64);
    b.write('II', 0, 'latin1');
    b.writeUInt16LE(42, 2);
    b.writeUInt32LE(16, 4);
    b.write('CR', 8, 'latin1');
    b.writeUInt16LE(2, 10);
    b.writeUInt32LE(32, 12);
    return b;
  })(),
  'llvm.bc': Buffer.concat([ascii('BC'), Buffer.from([0xc0, 0xde, 0x35, 0x14, 0x00, 0x00, 0x05, 0x00])]),
  'qcow2.qcow2': Buffer.concat([ascii('QFI'), Buffer.from([0xfb, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00]), Buffer.alloc(24)]),
  'x509.der': Buffer.from('30820100020101308201', 'hex'),
  'par2.par2': Buffer.concat([ascii('PAR2'), Buffer.from([0x00]), ascii('PKT'), Buffer.alloc(32)]),
  'bzip3.bz3': Buffer.concat([ascii('BZ3v1'), Buffer.alloc(32)]),
  'dsf.dsf': Buffer.concat([ascii('DSD '), Buffer.from([0x1c, 0x00, 0x00, 0x00]), Buffer.alloc(24)]),
  'lz4.lz4': Buffer.concat([Buffer.from([0x04, 0x22, 0x4d, 0x18]), Buffer.alloc(32)]),
  'unix-ar.a': (() => {
    const b = Buffer.concat([ascii('!<arch>\n'), pad(ascii('hello.o/        0           0     0     100644  4         `\n'), 60), ascii('data')]);
    return b;
  })(),
  'compress.Z': Buffer.concat([Buffer.from([0x1f, 0x9d]), Buffer.alloc(32)]),
  'opus-packet.opus': Buffer.concat([ascii('OpusHead'), Buffer.from([0x01, 0x02, 0x00, 0x00, 0x80, 0xbb, 0x00, 0x00, 0x00, 0x00, 0x00])]),
  'ogg-opus.oga': (() => {
    const b = Buffer.concat([ascii('OggS'), Buffer.from([0x00]), Buffer.alloc(23), ascii('OpusHead')]);
    return pad(b, 40);
  })(),

  // OLE2 subtypes. CLSIDs are the on-disk byte order mimetype uses.
  'ole-msi.msi': ole([0x84,0x10,0x0c,0x00,0x00,0x00,0x00,0x00,0xc0,0x00,0x00,0x00,0x00,0x00,0x00,0x46]),
  'ole-msg.msg': ole([0x0b,0x0d,0x02,0x00,0x00,0x00,0x00,0x00,0xc0,0x00,0x00,0x00,0x00,0x00,0x00,0x46]),
  'ole-pub.pub': ole([0x01,0x12,0x02,0x00,0x00,0x00,0x00,0x00,0x00,0xc0,0x00,0x00,0x00,0x00,0x00,0x46]),
  'ole-doc.doc': ole([0x06,0x09,0x02,0x00,0x00,0x00,0x00,0x00,0xc0,0x00,0x00,0x00,0x00,0x00,0x00,0x46]),
  'ole-xls.xls': ole([0x10,0x08,0x02,0x00,0x00,0x00,0x00,0x00]),
  'ole-ppt.ppt': ole([0x10,0x8d,0x81,0x64,0x9b,0x4f,0xcf,0x11,0x86,0xea,0x00,0xaa,0x00,0xb9,0x29,0xe8]),
  'ole-generic.bin': ole(new Array(16).fill(0)),
  'ole-worddocument.bin': ole(new Array(16).fill(0), 'WordDocument'),
  'ole-book.bin': ole(new Array(16).fill(0), 'Book'),
  'ole-powerpoint-document.bin': ole(new Array(16).fill(0), 'PowerPoint Document'),
  'ole-properties-msg.bin': ole(new Array(16).fill(0), '__properties_version1.0'),

  // XML sub-types.
  'rss.xml': ascii('<?xml version="1.0" encoding="UTF-8"?>\n<rss version="2.0"><channel><title>t</title></channel></rss>\n'),
  'atom.atom': ascii('<?xml version="1.0" encoding="utf-8"?>\n<feed xmlns="http://www.w3.org/2005/Atom"><title>t</title></feed>\n'),
  'kml.kml': ascii('<?xml version="1.0" encoding="UTF-8"?>\n<kml xmlns="http://www.opengis.net/kml/2.2"><Placemark/></kml>\n'),
  'gpx.gpx': ascii('<?xml version="1.0"?>\n<gpx xmlns="http://www.topografix.com/GPX/1/1" version="1.1"><wpt/></gpx>\n'),
  'xliff.xlf': ascii('<?xml version="1.0"?>\n<xliff xmlns="urn:oasis:names:tc:xliff:document:1.2" version="1.2"></xliff>\n'),
  'collada.dae': ascii('<?xml version="1.0"?>\n<COLLADA xmlns="http://www.collada.org/2005/11/COLLADASchema" version="1.4.1"></COLLADA>\n'),
  'gml.gml': ascii('<?xml version="1.0"?>\n<gml:FeatureCollection xmlns:gml="http://www.opengis.net/gml"></gml:FeatureCollection>\n'),
  'x3d.x3d': ascii('<?xml version="1.0"?>\n<X3D xmlns:xsd="http://www.w3.org/2001/XMLSchema-instance" version="3.2"></X3D>\n'),
  'tcx.tcx': ascii('<?xml version="1.0"?>\n<TrainingCenterDatabase xmlns="http://www.garmin.com/xmlschemas/TrainingCenterDatabase/v2"></TrainingCenterDatabase>\n'),
  'amf.amf': ascii('<?xml version="1.0"?>\n<amf unit="millimeter"></amf>\n'),
  'threemf.3mf': ascii('<?xml version="1.0"?>\n<model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02"></model>\n'),
  'xfdf.xfdf': ascii('<?xml version="1.0"?>\n<xfdf xmlns="http://ns.adobe.com/xfdf/"></xfdf>\n'),
  'owl.owl': ascii('<?xml version="1.0"?>\n<Ontology xmlns="http://www.w3.org/2002/07/owl#"></Ontology>\n'),
  'cyclonedx-xml.xml': ascii('<?xml version="1.0"?>\n<bom xmlns="http://cyclonedx.org/schema/bom/1.6"></bom>\n'),

  // Netpbm (text variants: Go requires the text detector to pass first).
  'pbm.pbm': ascii('P1\n# a comment\n2 2\n1 0\n0 1\n'),
  'pgm.pgm': ascii('P2\n2 2\n255\n0 1\n2 3\n'),
  'ppm.ppm': ascii('P3\n1 1\n255\n255 0 0\n'),
  'pam.pam': ascii('P7\nWIDTH 1\nHEIGHT 1\nDEPTH 3\nMAXVAL 255\nTUPLTYPE RGB\nENDHDR\n255 0 0\n'),

  // RFC 822 email and GEDCOM.
  'email.eml': ascii('From: alice@example.test\nTo: bob@example.test\nSubject: hello\nMessage-ID: <1@example.test>\n\nbody\n'),
  'gedcom.ged': ascii('0 HEAD\n1 GEDC\n2 VERS 5.5.1\n0 NOTE hello\n'),

  // JSON sub-types.
  'geojson.geojson': ascii('{"type":"Feature","geometry":{"type":"Point","coordinates":[0,0]},"properties":{}}\n'),
  'har.har': ascii('{"log":{"version":"1.2","creator":{"name":"x","version":"1"},"entries":[]}}\n'),
  'gltf.gltf': ascii('{"asset":{"version":"2.0"},"scenes":[]}\n'),
  'cyclonedx-json.json': ascii('{"bomFormat":"CycloneDX","specVersion":"1.6","version":1}\n'),

  // Sanity anchors.
  'png.png': Buffer.from('89504e470d0a1a0a0000000d4948445200000001000000010806000000', 'hex'),
  'pdf.pdf': ascii('%PDF-1.7\n%\xe2\xe3\xcf\xd3\n1 0 obj\n<<>>\nendobj\n'),
  'json-plain.json': ascii('{"hello":"world"}\n'),
  'text.txt': ascii('hello world\n'),
};
for (const [name, bytes] of Object.entries(byId)) fs.writeFileSync(path.join(out, name), bytes);
console.log(`wrote ${Object.keys(byId).length} fixtures to ${out}`);
