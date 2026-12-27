//! Write first inputs into `corpus/`. Without them, a fuzzer needs much longer to find out how
//! a file, a text or a module looks.

use std::fs;
use std::path::Path;

/// Files of every kind, taken apart.
const FILES: [&str; 4] = ["types", "coders", "repeated", "empty"];

const CSV: &str = "id,name,price,day,at,ok,uuid
1,\"a, \"\"b\"\"\",0.5,2026-03-01,2026-03-01T08:15:00Z,true,6f7ccac8-a944-6a94-7f37-40b9a35e4d42
-2,NULL,1e3,2026-03-02,2026-03-01 08:15:00.125+02:00,false,
007,é,,1969-12-31,,NA,6f7ccac8-a944-6a94-7f37-40b9a35e4d43
";

const JSON: &str = r#"{"id":1,"name":"a","at":"2026-03-01T08:15:00Z","list":[1,2.5,null],"in":{"x":[{"y":true}]}}
{"id":-2,"name":null,"at":"2026-03-01 08:15:00.125+02:00","list":[],"in":{"x":[],"z":18446744073709551615}}
{"id":1e3,"list":["b"],"in":null}
"#;

const AVRO: &str = r#"{"type":"record","name":"R","namespace":"n","fields":[
{"name":"a","type":["null","long"],"default":null},
{"name":"b","type":{"type":"array","items":{"type":"record","name":"S","fields":[{"name":"x","type":"int"}]}}},
{"name":"c","type":{"type":"map","values":["null","S","string"]}},
{"name":"d","type":{"type":"enum","name":"E","symbols":["A","B"]}},
{"name":"e","type":{"type":"bytes","logicalType":"decimal","precision":10,"scale":2}},
{"name":"f","type":{"type":"fixed","name":"F","size":16,"logicalType":"uuid"}},
{"name":"g","type":{"type":"long","logicalType":"timestamp-micros"}},
{"name":"h","type":["float","double","boolean","bytes"]}]}"#;

/// Modules, and records in hexadecimal digits. `80(ABCD)` puts the length before the content.
const ASN1: [(&str, &str); 3] = [
    (
        "M DEFINITIONS IMPLICIT TAGS ::= BEGIN
T ::= CHOICE { data [78] Data, voice [79] Voice }
Data ::= SET { id [0] OCTET STRING, address [1] Address OPTIONAL,
volumes [2] SEQUENCE OF Volume OPTIONAL, seconds [3] INTEGER, failed [4] NULL OPTIONAL }
Address ::= CHOICE { v4 [0] OCTET STRING, text [1] IA5String }
Volume ::= SEQUENCE { up [0] INTEGER, down [1] INTEGER DEFAULT 0 }
Voice ::= SEQUENCE { number [0] UTF8String, ... } END",
        "BF4E(80(ABCD) A1(80(0A000001)) A2(30(80(05)) 30(80(07) 81(02))) 83(64))
         BF4F(80(3432)) BF4E80 A080 04(AB) 2480 04(CD) 04(EF) 0000 0000 A180 81(41) 0000
         A280 3080 80(05) 0000 0000 83(64) 0000 BF4E(80(FF) 83(FF7F))",
    ),
    (
        "M DEFINITIONS IMPLICIT TAGS ::= BEGIN
TimeStamp ::= OCTET STRING (SIZE(9)) TBCD-STRING ::= OCTET STRING
IMSI ::= TBCD-STRING (SIZE (3..8)) AddressString ::= OCTET STRING (SIZE (1..20))
MSISDN ::= AddressString CalledNumber ::= OCTET STRING
T ::= SET { start [0] TimeStamp, imsi [2] IMSI OPTIONAL, msisdn [3] MSISDN OPTIONAL,
called [4] CalledNumber OPTIONAL, times [5] SEQUENCE OF TimeStamp OPTIONAL,
who [6] CHOICE { a [0] IMSI, b [1] CalledNumber } OPTIONAL } END",
        "31(80(240501123456 2B0200) 82(64000021436587F9) 83(91 947121436587) 84(21 83 2143F5)
         A5(04(240501000000 2B0000) 04(000101000000 2B0000)) A6(81(81 A1CB)))
         31(80(990101000000 2B0000) 84(21 80) A6(80(21F3)))",
    ),
    (
        "M {a (0) 1} DEFINITIONS AUTOMATIC TAGS ::= BEGIN EXPORTS ALL; IMPORTS U FROM N;
-- A comment -- T ::= SEQUENCE { a INTEGER { x (0) }, ..., b BOOLEAN DEFAULT TRUE, c REAL,
..., COMPONENTS OF V, d ENUMERATED { e, f (5) }, g SET OF U OPTIONAL }
V ::= SEQUENCE { h GeneralizedTime, i UTCTime, j BIT STRING, k OBJECT IDENTIFIER } END
N DEFINITIONS ::= BEGIN U ::= [PRIVATE 3] IMPLICIT PrintableString (SIZE (0..9)) END",
        "30(80(01) 81(00) 82(80 01 03))",
    ),
];

fn hex(text: &str) -> Vec<u8> {
    let mut open = vec![Vec::new()];
    let mut digits = String::new();
    for c in text.chars().filter(|c| !c.is_whitespace()) {
        match c {
            '(' => open.push(Vec::new()),
            ')' => {
                let content = open.pop().unwrap();
                let outer = open.last_mut().unwrap();
                outer.push(content.len() as u8);
                outer.extend(content);
            }
            digit => digits.push(digit),
        }
        if digits.len() == 2 {
            open.last_mut()
                .unwrap()
                .push(u8::from_str_radix(&digits, 16).unwrap());
            digits.clear();
        }
    }
    open.concat()
}

fn main() -> std::io::Result<()> {
    let crate_folder = Path::new(env!("CARGO_MANIFEST_DIR"));
    let corpus = std::env::args_os()
        .nth(1)
        .map_or(crate_folder.join("corpus"), Into::into);
    let write = |target: &str, name: &str, bytes: &[u8]| {
        fs::create_dir_all(corpus.join(target))?;
        fs::write(corpus.join(target).join(name), bytes)
    };
    for name in FILES {
        let path = crate_folder.join(format!("../tests/fixtures/archive/{name}.protium"));
        write("file", name, &protium_fuzz::parts::split(&fs::read(path)?))?;
    }
    write("texts", "csv", CSV.as_bytes())?;
    write("texts", "json", JSON.as_bytes())?;
    write("texts", "avro", AVRO.as_bytes())?;
    for (i, (modules, records)) in ASN1.iter().enumerate() {
        let input = [modules.as_bytes(), &[0], &hex(records)].concat();
        write("asn1", &format!("records{i}"), &input)?;
    }
    Ok(())
}
