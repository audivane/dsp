//! Estimates the decoded size of an ONNX file's protobuf encoding before it
//! is decoded. Decoding allocates per field, not per byte: a 2-byte empty node becomes
//! a few hundred bytes of `NodeProto`, so a file within the size limit
//! could decode to many gigabytes. This walk follows the schema the decoder
//! uses (`tract_onnx::pb`), counts repeated fields against fixed caps,
//! estimates the decoded size and refuses parts the checks refuse anyway
//! (subgraphs, functions, sparse and string tensors, non-tensor types).
//! Fields it does not know are skipped by the decoder without allocating
//! beyond their bytes, which the estimate counts.

/// Most nodes, stored tensors or interface entries in a graph.
pub const MAX_GRAPH_ITEMS: usize = 100_000;
/// Most attributes on one node.
const MAX_ATTRIBUTES: usize = 64;
/// Most inputs or outputs of one node.
const MAX_NODE_IO: usize = 256;
/// Most entries in other repeated fields (opsets, metadata, strings).
const MAX_SMALL_LIST: usize = 1024;
/// Most values in a numeric list (dims, attribute lists, typed tensor
/// data are bounded by the file size and the estimate instead).
const MAX_DIMS: usize = 8;
const MAX_ATTR_VALUES: usize = crate::onnx_check::MAX_ATTR_VALUES;
/// Most tensors in one attribute.
const MAX_ATTR_TENSORS: usize = 16;
/// Decoded size allowed: this many times the file, plus a fixed margin
/// ([`audivane_platform::memory::wire_decoded_bound`]).
use audivane_platform::memory::wire_decoded_bound;

use tract_onnx::pb;

/// Decoded size of one message of kind `T`: twice its in-memory size,
/// since repeated fields grow by doubling.
fn msg<T>() -> u64 {
    2 * std::mem::size_of::<T>() as u64
}
/// One string or byte field (its bytes are counted separately), and one
/// value in a repeated numeric field, both doubled for growth.
const STRING_COST: u64 = 2 * std::mem::size_of::<String>() as u64;
const SCALAR_COST: u64 = 2 * 8;

type R<T> = Result<T, String>;

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn varint(&mut self) -> R<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = *self.buf.get(self.pos).ok_or("truncated")?;
            self.pos += 1;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err("bad varint".into())
    }

    fn take(&mut self, n: usize) -> R<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or("truncated")?;
        let s = self.buf.get(self.pos..end).ok_or("truncated")?;
        self.pos = end;
        Ok(s)
    }

    fn done(&self) -> bool {
        self.pos >= self.buf.len()
    }
}

/// One field: its number and, for length-delimited fields, the payload.
enum Field<'a> {
    Scalar,
    Bytes(&'a [u8]),
}

fn fields<'a>(buf: &'a [u8], mut f: impl FnMut(u64, Field<'a>) -> R<()>) -> R<()> {
    let mut r = Reader { buf, pos: 0 };
    while !r.done() {
        let key = r.varint()?;
        let (num, wt) = (key >> 3, key & 7);
        if num == 0 {
            return Err("field 0".into());
        }
        let field = match wt {
            0 => {
                r.varint()?;
                Field::Scalar
            }
            1 => {
                r.take(8)?;
                Field::Scalar
            }
            5 => {
                r.take(4)?;
                Field::Scalar
            }
            2 => {
                let n = usize::try_from(r.varint()?).map_err(|_| "too long")?;
                Field::Bytes(r.take(n)?)
            }
            _ => return Err("unsupported wire type".into()),
        };
        f(num, field)?;
    }
    Ok(())
}

struct Walk {
    cost: u64,
}

fn count(c: &mut usize, max: usize, what: &str) -> R<()> {
    *c += 1;
    if *c > max {
        return Err(format!("too many {what}"));
    }
    Ok(())
}

/// Values in a packed or single numeric field.
fn numbers(field: &Field, fixed: Option<usize>) -> R<usize> {
    Ok(match (field, fixed) {
        (Field::Scalar, _) => 1,
        (Field::Bytes(b), Some(w)) => b.len() / w,
        // Varints: one per byte without the continuation bit.
        (Field::Bytes(b), None) => b.iter().filter(|&&x| x & 0x80 == 0).count(),
    })
}

fn bytes<'a>(field: &Field<'a>, what: &str) -> R<&'a [u8]> {
    match field {
        Field::Bytes(b) => Ok(b),
        Field::Scalar => Err(format!("{what}: unexpected encoding")),
    }
}

impl Walk {
    fn leaf(&mut self, field: &Field) {
        self.cost += match field {
            Field::Scalar => SCALAR_COST,
            Field::Bytes(b) => STRING_COST + b.len() as u64,
        };
    }

    fn model(&mut self, buf: &[u8]) -> R<()> {
        self.cost += msg::<pb::ModelProto>();
        let (mut opsets, mut meta) = (0, 0);
        fields(buf, |num, f| match num {
            7 => self.graph(bytes(&f, "graph")?),
            8 => {
                count(&mut opsets, MAX_SMALL_LIST, "opsets")?;
                self.small_message(&f)
            }
            14 => {
                count(&mut meta, MAX_SMALL_LIST, "metadata entries")?;
                self.small_message(&f)
            }
            20 => Err("training information is not supported".into()),
            25 => Err("model-local functions are not supported".into()),
            _ => {
                self.leaf(&f);
                Ok(())
            }
        })
    }

    /// A message of strings and scalars only (opset, metadata entry).
    fn small_message(&mut self, f: &Field) -> R<()> {
        self.cost += msg::<pb::StringStringEntryProto>().max(msg::<pb::OperatorSetIdProto>());
        fields(bytes(f, "entry")?, |_, f| {
            self.leaf(&f);
            Ok(())
        })
    }

    fn graph(&mut self, buf: &[u8]) -> R<()> {
        self.cost += msg::<pb::GraphProto>();
        let (mut nodes, mut inits, mut io, mut meta) = (0, 0, 0, 0);
        fields(buf, |num, f| match num {
            1 => {
                count(&mut nodes, MAX_GRAPH_ITEMS, "nodes")?;
                self.node(bytes(&f, "node")?)
            }
            5 => {
                count(&mut inits, MAX_GRAPH_ITEMS, "stored tensors")?;
                self.tensor(bytes(&f, "tensor")?)
            }
            11..=13 => {
                count(&mut io, MAX_GRAPH_ITEMS, "interface entries")?;
                self.value_info(bytes(&f, "value info")?)
            }
            15 => Err("sparse initializers are not supported".into()),
            14 => Err("quantization annotations are not supported".into()),
            16 => {
                count(&mut meta, MAX_SMALL_LIST, "metadata entries")?;
                self.small_message(&f)
            }
            _ => {
                self.leaf(&f);
                Ok(())
            }
        })
    }

    fn node(&mut self, buf: &[u8]) -> R<()> {
        self.cost += msg::<pb::NodeProto>();
        let (mut io, mut attrs, mut meta) = (0, 0, 0);
        fields(buf, |num, f| match num {
            1 | 2 => {
                count(&mut io, 2 * MAX_NODE_IO, "node inputs and outputs")?;
                self.leaf(&f);
                Ok(())
            }
            5 => {
                count(&mut attrs, MAX_ATTRIBUTES, "attributes")?;
                self.attribute(bytes(&f, "attribute")?)
            }
            9 => {
                count(&mut meta, MAX_SMALL_LIST, "metadata entries")?;
                self.small_message(&f)
            }
            _ => {
                self.leaf(&f);
                Ok(())
            }
        })
    }

    fn attribute(&mut self, buf: &[u8]) -> R<()> {
        self.cost += msg::<pb::AttributeProto>();
        let (mut floats, mut ints, mut strings, mut tensors) = (0, 0, 0, 0);
        fields(buf, |num, f| match num {
            5 => self.tensor(bytes(&f, "tensor")?),
            6 | 11 => Err("subgraphs are not supported".into()),
            22 | 23 => Err("sparse tensors are not supported".into()),
            15 => Err("type attributes are not supported".into()),
            7 => {
                floats += numbers(&f, Some(4))?;
                if floats > MAX_ATTR_VALUES {
                    return Err("an attribute list is too long".into());
                }
                self.cost += SCALAR_COST * numbers(&f, Some(4))? as u64 + STRING_COST;
                Ok(())
            }
            8 => {
                ints += numbers(&f, None)?;
                if ints > MAX_ATTR_VALUES {
                    return Err("an attribute list is too long".into());
                }
                self.cost += SCALAR_COST * numbers(&f, None)? as u64 + STRING_COST;
                Ok(())
            }
            9 => {
                count(&mut strings, MAX_SMALL_LIST, "attribute strings")?;
                self.leaf(&f);
                Ok(())
            }
            10 => {
                count(&mut tensors, MAX_ATTR_TENSORS, "attribute tensors")?;
                self.tensor(bytes(&f, "tensor")?)
            }
            _ => {
                self.leaf(&f);
                Ok(())
            }
        })
    }

    fn tensor(&mut self, buf: &[u8]) -> R<()> {
        self.cost += msg::<pb::TensorProto>();
        let mut dims = 0;
        let mut ext = 0;
        fields(buf, |num, f| {
            let values = match num {
                1 => {
                    dims += numbers(&f, None)?;
                    if dims > MAX_DIMS {
                        return Err("a tensor has too many dimensions".into());
                    }
                    numbers(&f, None)?
                }
                3 => return Err("segmented tensors are not supported".into()),
                4 => numbers(&f, Some(4))?,
                10 | 11 => numbers(&f, if num == 10 { Some(8) } else { None })?,
                5 | 7 => numbers(&f, None)?,
                6 => return Err("string tensors are not supported".into()),
                13 => {
                    count(&mut ext, MAX_SMALL_LIST, "external data entries")?;
                    self.small_message(&f)?;
                    return Ok(());
                }
                _ => {
                    self.leaf(&f);
                    return Ok(());
                }
            };
            self.cost += SCALAR_COST * values as u64 + STRING_COST;
            Ok(())
        })
    }

    fn value_info(&mut self, buf: &[u8]) -> R<()> {
        self.cost += msg::<pb::ValueInfoProto>();
        fields(buf, |num, f| match num {
            2 => self.type_proto(bytes(&f, "type")?),
            _ => {
                self.leaf(&f);
                Ok(())
            }
        })
    }

    fn type_proto(&mut self, buf: &[u8]) -> R<()> {
        self.cost += msg::<pb::TypeProto>();
        fields(buf, |num, f| match num {
            1 => self.tensor_type(bytes(&f, "tensor type")?),
            4 | 5 | 8 | 9 => Err("only tensor inputs and outputs are supported".into()),
            _ => {
                self.leaf(&f);
                Ok(())
            }
        })
    }

    fn tensor_type(&mut self, buf: &[u8]) -> R<()> {
        self.cost += msg::<pb::type_proto::Tensor>();
        fields(buf, |num, f| match num {
            2 => {
                self.cost += msg::<pb::TensorShapeProto>();
                let mut dims = 0;
                fields(bytes(&f, "shape")?, |num, f| {
                    if num == 1 {
                        count(&mut dims, MAX_DIMS, "dimensions")?;
                        self.cost += msg::<pb::tensor_shape_proto::Dimension>();
                        return fields(bytes(&f, "dimension")?, |_, f| {
                            self.leaf(&f);
                            Ok(())
                        });
                    }
                    self.leaf(&f);
                    Ok(())
                })
            }
            _ => {
                self.leaf(&f);
                Ok(())
            }
        })
    }
}

/// Walk `bytes` (an encoded `ModelProto`), refuse it if decoding it could
/// allocate far more than its size, and return the estimated decoded size.
pub fn check(bytes: &[u8]) -> R<u64> {
    let mut w = Walk { cost: 0 };
    w.model(bytes)?;
    let allowed = wire_decoded_bound(bytes.len() as u64);
    if w.cost > allowed {
        return Err(format!("decoding would need about {} MB", w.cost >> 20));
    }
    Ok(w.cost)
}
