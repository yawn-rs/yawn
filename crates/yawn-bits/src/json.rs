use crate::schema::text;
use crate::{Bits, PREALLOC, Reader, put_varint};
use serde_json::{Map, Number, Value};

impl Bits for Value {
    const SCHEMA: u64 = text("serde_json::Value");

    fn put(&self, w: &mut Vec<u8>) {
        match self {
            Value::Null => w.push(0),
            Value::Bool(false) => w.push(1),
            Value::Bool(true) => w.push(2),
            Value::Number(n) => {
                if let Some(v) = n.as_u64() {
                    w.push(3);
                    put_varint(w, v);
                } else if let Some(v) = n.as_i64() {
                    w.push(4);
                    w.extend_from_slice(&v.to_le_bytes());
                } else {
                    w.push(5);
                    w.extend_from_slice(&n.as_f64().unwrap_or(0.0).to_le_bytes());
                }
            }
            Value::String(s) => {
                w.push(6);
                s.put(w);
            }
            Value::Array(items) => {
                w.push(7);
                put_varint(w, items.len() as u64);
                for item in items {
                    item.put(w);
                }
            }
            Value::Object(map) => {
                w.push(8);
                put_varint(w, map.len() as u64);
                for (key, value) in map {
                    key.put(w);
                    value.put(w);
                }
            }
        }
    }

    fn get(r: &mut Reader) -> Self {
        match r.byte() {
            0 => Value::Null,
            1 => Value::Bool(false),
            2 => Value::Bool(true),
            3 => Value::from(r.varint()),
            4 => match <[u8; 8]>::try_from(r.take(8)) {
                Ok(b) => Value::from(i64::from_le_bytes(b)),
                Err(_) => Value::Null,
            },
            5 => match <[u8; 8]>::try_from(r.take(8)) {
                Ok(b) => Number::from_f64(f64::from_le_bytes(b)).map_or(Value::Null, Value::Number),
                Err(_) => Value::Null,
            },
            6 => Value::String(String::get(r)),
            7 => {
                let n = r.len(1);
                if !r.enter() {
                    return Value::Null;
                }
                let mut items = Vec::with_capacity(n.min(PREALLOC));
                for _ in 0..n {
                    items.push(<Value as Bits>::get(r));
                }
                r.leave();
                Value::Array(items)
            }
            8 => {
                let n = r.len(2);
                if !r.enter() {
                    return Value::Null;
                }
                let mut map = Map::new();
                for _ in 0..n {
                    let key = String::get(r);
                    let value = <Value as Bits>::get(r);
                    map.insert(key, value);
                }
                r.leave();
                Value::Object(map)
            }
            _ => {
                r.fail("not a json value");
                Value::Null
            }
        }
    }
}
