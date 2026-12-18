use std::fmt::Write as _;

pub fn html() -> Vec<u8> {
    let mut source = String::with_capacity(64 * 1024);
    source.push_str("<!doctype html><html><head><meta charset=\"utf-8\"><title>Brutli benchmark</title></head><body><main>\n");
    for section in 0..320 {
        let class = section % 7;
        let score = (section * 17) % 1000;
        writeln!(
            source,
            "<section class=\"card group-{class}\" data-index=\"{section}\"><h2>Benchmark item {section}</h2><p>This generated document contains repeated HTML structure with changing identifiers, labels, and values.</p><a href=\"/items/{section}?score={score}\">Open item</a></section>"
        )
        .unwrap();
    }
    source.push_str("</main></body></html>\n");
    source.into_bytes()
}

pub fn css() -> Vec<u8> {
    let mut source = String::with_capacity(48 * 1024);
    source.push_str(":root{--bg:#fff;--fg:#182026;--accent:#2d72d2;--muted:#5f6b7a}\n");
    for rule in 0..160 {
        let shade = 16 + (rule * 37) % 224;
        let width = 12 + (rule * 11) % 97;
        writeln!(
            source,
            ".card-{rule}>{{margin:{width}px auto;padding:12px 18px;border-radius:{radius}px;background:rgb({shade}, {shade2}, 240);color:var(--fg);}}\n.card-{rule} .title{{font:600 16px/1.3 system-ui;color:var(--accent);}}\n@media (min-width: 720px){{.card-{rule}{{width:{width2}%;display:grid;grid-template-columns:2fr 1fr;gap:16px;}}}}",
            radius = rule % 9 + 2,
            shade2 = 256 - shade,
            width2 = 40 + (rule * 7) % 55,
        )
        .unwrap();
    }
    source.into_bytes()
}

pub fn json() -> Vec<u8> {
    let mut source = String::with_capacity(64 * 1024);
    source.push_str("{\"version\":1,\"items\":[");
    for item in 0..512 {
        if item != 0 {
            source.push(',');
        }
        let group = item % 11;
        let active = item % 3 != 0;
        let score = (item * 7919) % 100_000;
        write!(
            source,
            "{{\"id\":{item},\"group\":\"group-{group}\",\"active\":{active},\"score\":{score},\"name\":\"generated benchmark item {item}\",\"tags\":[\"brotli\",\"rust\",\"group-{group}\"]}}"
        )
        .unwrap();
    }
    source.push_str("]}");
    source.into_bytes()
}

pub fn javascript() -> Vec<u8> {
    let mut source = String::with_capacity(64 * 1024);
    source.push_str("export const records = [];\n");
    for item in 0..384 {
        let group = item % 13;
        writeln!(
            source,
            "records.push({{id:{item}, group:'group-{group}', value:{}, label:'generated-item-{item}'}});",
            item * 31
        )
        .unwrap();
        writeln!(
            source,
            "if (records[{item}].value % 2 === 0) {{ records[{item}].label = records[{item}].label.toUpperCase(); }}"
        )
        .unwrap();
    }
    source.push_str(
        "export function total(){ return records.reduce((sum, item) => sum + item.value, 0); }\n",
    );
    source.into_bytes()
}

pub fn font() -> Vec<u8> {
    let mut source = Vec::with_capacity(48 * 1024);
    source.extend_from_slice(b"OTTO\x00\x0c\x00\x80\x00\x03\x00\x20");
    source.extend_from_slice(b"cmapheadhheahmtxglyf kern GPOS");
    let mut state = 0x9e37_79b9_u32;
    for glyph in 0_u32..384 {
        source.extend_from_slice(&glyph.to_be_bytes());
        source.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0]);
        let contours = 1 + glyph % 5;
        source.push(contours as u8);
        for point in 0..contours * 3 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            source.extend_from_slice(&((point as u16 * 37 + glyph as u16) & 0x0fff).to_be_bytes());
            source.extend_from_slice(&((state & 0x0fff) as u16).to_be_bytes());
        }
    }
    source
}

pub fn structured_binary() -> Vec<u8> {
    let mut source = Vec::with_capacity(48 * 1024);
    let mut state = 0x9e37_79b9_u32;
    for record in 0_u32..1536 {
        source.extend_from_slice(b"BRUT");
        source.extend_from_slice(&record.to_le_bytes());
        source.extend_from_slice(&(record % 17).to_le_bytes());
        source.extend_from_slice(&[0, 0, 1, 0, 0, 0, 0, 1]);
        for _ in 0..24 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            source.push((state & 0xff) as u8);
        }
    }
    source
}

pub fn incompressible() -> Vec<u8> {
    let mut source = Vec::with_capacity(32 * 1024);
    let mut state = 0x243f_6a88_u32;
    for _ in 0..source.capacity() {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        source.push(state as u8);
    }
    source
}

pub fn small() -> Vec<u8> {
    b"<!doctype html><meta charset=utf-8><title>Small</title><p>Brotli compresses short messages with a static dictionary and compact Huffman trees. This sample is deliberately small.</p>".to_vec()
}
