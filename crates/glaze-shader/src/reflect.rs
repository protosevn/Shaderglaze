//! A small SPIR-V reader that extracts just what binding a slang pass needs:
//! uniform and push-constant members by name, and sampled textures by name.
//!
//! It expects unoptimised modules, because names are how slang shaders say
//! what they want.

use std::collections::{HashMap, HashSet};

use crate::{Error, Result};

const MAGIC: u32 = 0x0723_0203;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberType {
    Float,
    Int,
    Uint,
    Vec2,
    Vec3,
    Vec4,
    Mat4,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BlockMember {
    pub name: String,
    pub offset: u32,
    pub ty: MemberType,
    /// Whether the shader reads it. Most shaders declare more than they use.
    pub used: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UniformBlock {
    pub binding: u32,
    pub size: u32,
    pub members: Vec<BlockMember>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampledTexture {
    pub name: String,
    pub binding: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Reflection {
    pub uniforms: Option<UniformBlock>,
    pub push_constants: Option<UniformBlock>,
    pub textures: Vec<SampledTexture>,
}

/// Something the vertex stage passes to the fragment stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Varying {
    pub location: u32,
    /// How many locations it takes up.
    pub slots: u32,
    /// `None` for arrays and such.
    pub ty: Option<MemberType>,
}

/// What the fragment stage reads although the vertex stage does not write it.
pub(crate) fn unwritten(vertex: &[u32], fragment: &[u32]) -> Result<Vec<Varying>> {
    let written = Module::parse(vertex)?.varyings(STORAGE_OUTPUT);
    let mut read = Module::parse(fragment)?.varyings(STORAGE_INPUT);
    read.retain(|r| {
        let overlaps =
            |w: &Varying| w.location < r.location + r.slots && r.location < w.location + w.slots;
        !written.iter().any(overlaps)
    });
    Ok(read)
}

impl Reflection {
    pub fn from_spirv(words: &[u32]) -> Result<Self> {
        Module::parse(words)?.reflect()
    }

    /// Combines the stages of one pass. They share a pipeline layout, so a
    /// block that appears in both has to cover the larger declaration.
    pub fn merge(mut self, other: Self) -> Result<Self> {
        self.uniforms = merge_blocks(self.uniforms, other.uniforms)?;
        self.push_constants = merge_blocks(self.push_constants, other.push_constants)?;
        for texture in other.textures {
            if !self.textures.contains(&texture) {
                self.textures.push(texture);
            }
        }
        self.textures.sort_by_key(|t| t.binding);
        Ok(self)
    }

    pub fn members(&self) -> impl Iterator<Item = &BlockMember> {
        [&self.uniforms, &self.push_constants]
            .into_iter()
            .flatten()
            .flat_map(|b| &b.members)
    }
}

fn merge_blocks(a: Option<UniformBlock>, b: Option<UniformBlock>) -> Result<Option<UniformBlock>> {
    let (mut a, b) = match (a, b) {
        (Some(a), Some(b)) => (a, b),
        (a, b) => return Ok(a.or(b)),
    };
    if a.binding != b.binding {
        return Err(Error::Spirv(
            "the stages disagree on the uniform block binding".into(),
        ));
    }
    a.size = a.size.max(b.size);
    for member in b.members {
        let same = |m: &&mut BlockMember| m.name == member.name && m.offset == member.offset;
        match a.members.iter_mut().find(same) {
            Some(existing) => existing.used |= member.used,
            None => a.members.push(member),
        }
    }
    Ok(Some(a))
}

mod op {
    pub const NAME: u32 = 5;
    pub const MEMBER_NAME: u32 = 6;
    pub const TYPE_INT: u32 = 21;
    pub const TYPE_FLOAT: u32 = 22;
    pub const TYPE_VECTOR: u32 = 23;
    pub const TYPE_MATRIX: u32 = 24;
    pub const TYPE_SAMPLED_IMAGE: u32 = 27;
    pub const TYPE_ARRAY: u32 = 28;
    pub const TYPE_STRUCT: u32 = 30;
    pub const TYPE_POINTER: u32 = 32;
    pub const CONSTANT: u32 = 43;
    pub const VARIABLE: u32 = 59;
    pub const LOAD: u32 = 61;
    pub const ACCESS_CHAIN: u32 = 65;
    pub const IN_BOUNDS_ACCESS_CHAIN: u32 = 66;
    pub const DECORATE: u32 = 71;
    pub const MEMBER_DECORATE: u32 = 72;
}

const DECORATION_LOCATION: u32 = 30;
const DECORATION_BINDING: u32 = 33;
const DECORATION_DESCRIPTOR_SET: u32 = 34;
const DECORATION_OFFSET: u32 = 35;

const STORAGE_UNIFORM_CONSTANT: u32 = 0;
const STORAGE_INPUT: u32 = 1;
const STORAGE_UNIFORM: u32 = 2;
const STORAGE_OUTPUT: u32 = 3;
const STORAGE_PUSH_CONSTANT: u32 = 9;

#[derive(Debug, Clone)]
enum Type {
    Int { signed: bool },
    Float,
    Vector { of: u32, count: u32 },
    Matrix { column: u32, count: u32 },
    Array { of: u32, length: u32 },
    Struct { members: Vec<u32> },
    SampledImage,
    Pointer { to: u32 },
}

#[derive(Default)]
struct Module {
    names: HashMap<u32, String>,
    member_names: HashMap<(u32, u32), String>,
    offsets: HashMap<(u32, u32), u32>,
    locations: HashMap<u32, u32>,
    bindings: HashMap<u32, u32>,
    sets: HashMap<u32, u32>,
    types: HashMap<u32, Type>,
    constants: HashMap<u32, u32>,
    /// (pointer type, id, storage class)
    variables: Vec<(u32, u32, u32)>,
    /// (variable, id of the constant that indexes it)
    accesses: HashSet<(u32, u32)>,
    loads: HashSet<u32>,
}

impl Module {
    fn parse(words: &[u32]) -> Result<Self> {
        let bad = |why: &str| Error::Spirv(why.to_owned());
        if words.len() < 5 || words[0] != MAGIC {
            return Err(bad("missing header"));
        }
        let mut module = Self::default();
        let mut at = 5;
        while at < words.len() {
            let count = (words[at] >> 16) as usize;
            let opcode = words[at] & 0xffff;
            if count == 0 || at + count > words.len() {
                return Err(bad("truncated instruction"));
            }
            module
                .instruction(opcode, &words[at + 1..at + count])
                .ok_or_else(|| bad("malformed instruction"))?;
            at += count;
        }
        Ok(module)
    }

    fn instruction(&mut self, opcode: u32, args: &[u32]) -> Option<()> {
        let arg = |i: usize| args.get(i).copied();
        match opcode {
            op::NAME => {
                self.names.insert(arg(0)?, string(args.get(1..)?));
            }
            op::MEMBER_NAME => {
                self.member_names
                    .insert((arg(0)?, arg(1)?), string(args.get(2..)?));
            }
            op::DECORATE => match arg(1)? {
                DECORATION_LOCATION => {
                    self.locations.insert(arg(0)?, arg(2)?);
                }
                DECORATION_BINDING => {
                    self.bindings.insert(arg(0)?, arg(2)?);
                }
                DECORATION_DESCRIPTOR_SET => {
                    self.sets.insert(arg(0)?, arg(2)?);
                }
                _ => {}
            },
            op::MEMBER_DECORATE if arg(2)? == DECORATION_OFFSET => {
                self.offsets.insert((arg(0)?, arg(1)?), arg(3)?);
            }
            op::TYPE_INT => {
                let signed = arg(2)? != 0;
                self.types.insert(arg(0)?, Type::Int { signed });
            }
            op::TYPE_FLOAT => {
                self.types.insert(arg(0)?, Type::Float);
            }
            op::TYPE_VECTOR => {
                let (of, count) = (arg(1)?, arg(2)?);
                self.types.insert(arg(0)?, Type::Vector { of, count });
            }
            op::TYPE_MATRIX => {
                let (column, count) = (arg(1)?, arg(2)?);
                self.types.insert(arg(0)?, Type::Matrix { column, count });
            }
            op::TYPE_SAMPLED_IMAGE => {
                self.types.insert(arg(0)?, Type::SampledImage);
            }
            op::TYPE_ARRAY => {
                let (of, length) = (arg(1)?, arg(2)?);
                self.types.insert(arg(0)?, Type::Array { of, length });
            }
            op::TYPE_STRUCT => {
                let members = args.get(1..)?.to_vec();
                self.types.insert(arg(0)?, Type::Struct { members });
            }
            op::TYPE_POINTER => {
                self.types.insert(arg(0)?, Type::Pointer { to: arg(2)? });
            }
            op::CONSTANT => {
                self.constants.insert(arg(1)?, arg(2)?);
            }
            op::ACCESS_CHAIN | op::IN_BOUNDS_ACCESS_CHAIN => {
                if let Some(index) = arg(3) {
                    self.accesses.insert((arg(2)?, index));
                }
            }
            op::LOAD => {
                self.loads.insert(arg(2)?);
            }
            op::VARIABLE => self.variables.push((arg(0)?, arg(1)?, arg(2)?)),
            _ => {}
        }
        Some(())
    }

    fn reflect(&self) -> Result<Reflection> {
        let mut out = Reflection::default();
        for &(pointer, id, storage) in &self.variables {
            let Some(Type::Pointer { to }) = self.types.get(&pointer) else {
                continue;
            };
            match storage {
                STORAGE_PUSH_CONSTANT => out.push_constants = Some(self.block(id, *to, 0)?),
                STORAGE_UNIFORM => {
                    self.check_set(id)?;
                    if out.uniforms.is_some() {
                        return Err(Error::Spirv("more than one uniform block".into()));
                    }
                    out.uniforms = Some(self.block(id, *to, self.binding(id)?)?);
                }
                STORAGE_UNIFORM_CONSTANT
                    if matches!(self.types.get(to), Some(Type::SampledImage)) =>
                {
                    self.check_set(id)?;
                    out.textures.push(SampledTexture {
                        name: self.names.get(&id).cloned().unwrap_or_default(),
                        binding: self.binding(id)?,
                    });
                }
                _ => {}
            }
        }
        Ok(out)
    }

    fn varyings(&self, wanted: u32) -> Vec<Varying> {
        let variables = self.variables.iter().filter(|v| v.2 == wanted);
        variables
            .filter_map(|(pointer, id, _)| {
                let Some(&Type::Pointer { to }) = self.types.get(pointer) else {
                    return None;
                };
                Some(Varying {
                    location: *self.locations.get(id)?,
                    slots: self.slots(to),
                    ty: self.member_type(to),
                })
            })
            .collect()
    }

    fn slots(&self, id: u32) -> u32 {
        match self.types.get(&id) {
            Some(&Type::Matrix { column, count }) => self.slots(column) * count,
            Some(&Type::Array { of, length }) => {
                self.slots(of) * self.constants.get(&length).copied().unwrap_or(1)
            }
            Some(Type::Struct { members }) => members.iter().map(|&m| self.slots(m)).sum(),
            _ => 1,
        }
    }

    fn check_set(&self, id: u32) -> Result<()> {
        match self.sets.get(&id) {
            None | Some(0) => Ok(()),
            Some(set) => Err(Error::Spirv(format!(
                "slang shaders may only use descriptor set 0, not {set}"
            ))),
        }
    }

    fn binding(&self, id: u32) -> Result<u32> {
        self.bindings
            .get(&id)
            .copied()
            .ok_or_else(|| Error::Spirv("a resource has no binding".into()))
    }

    fn block(&self, variable: u32, ty: u32, binding: u32) -> Result<UniformBlock> {
        let Some(Type::Struct { members }) = self.types.get(&ty) else {
            return Err(Error::Spirv("a uniform is not a block".into()));
        };
        let mut block = UniformBlock {
            binding,
            ..Default::default()
        };
        let used: HashSet<u32> = self
            .accesses
            .iter()
            .filter(|(base, _)| *base == variable)
            .filter_map(|(_, index)| self.constants.get(index).copied())
            .collect();
        let all_used = self.loads.contains(&variable);
        for (index, &member) in members.iter().enumerate() {
            let key = (ty, index as u32);
            let offset = self.offsets.get(&key).copied().unwrap_or(0);
            block.size = block.size.max(offset + self.size(member));
            // Arrays and the like can't be driven by name, but still take room.
            if let (Some(name), Some(ty)) = (self.member_names.get(&key), self.member_type(member))
            {
                block.members.push(BlockMember {
                    name: name.clone(),
                    offset,
                    ty,
                    used: all_used || used.contains(&(index as u32)),
                });
            }
        }
        Ok(block)
    }

    fn member_type(&self, id: u32) -> Option<MemberType> {
        Some(match *self.types.get(&id)? {
            Type::Float => MemberType::Float,
            Type::Int { signed: true } => MemberType::Int,
            Type::Int { signed: false } => MemberType::Uint,
            Type::Vector { of, count } if matches!(self.types.get(&of), Some(Type::Float)) => {
                match count {
                    2 => MemberType::Vec2,
                    3 => MemberType::Vec3,
                    4 => MemberType::Vec4,
                    _ => return None,
                }
            }
            Type::Matrix { count: 4, .. } => MemberType::Mat4,
            _ => return None,
        })
    }

    fn size(&self, id: u32) -> u32 {
        match self.types.get(&id) {
            Some(Type::Int { .. } | Type::Float) => 4,
            Some(&Type::Vector { of, count }) => self.size(of) * count,
            // Both block layouts pad matrix columns to 16 bytes.
            Some(&Type::Matrix { column, count }) => self.size(column).next_multiple_of(16) * count,
            Some(&Type::Array { of, length }) => {
                let length = self.constants.get(&length).copied().unwrap_or(1);
                self.size(of).next_multiple_of(16) * length
            }
            _ => 0,
        }
    }
}

fn string(words: &[u32]) -> String {
    let bytes: Vec<u8> = words
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .take_while(|&b| b != 0)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_garbage() {
        assert!(Reflection::from_spirv(&[]).is_err());
        assert!(Reflection::from_spirv(&[1, 2, 3, 4, 5]).is_err());
        assert!(Reflection::from_spirv(&[MAGIC, 0, 0, 0, 0, 0]).is_err());
        assert!(Reflection::from_spirv(&[MAGIC, 0, 0, 0, 0, (9 << 16) | op::NAME]).is_err());
        assert!(Reflection::from_spirv(&[MAGIC, 0, 0, 0, 0, (1 << 16) | op::NAME]).is_err());
    }

    #[test]
    fn stages_must_agree_on_the_uniform_binding() {
        let with = |binding| Reflection {
            uniforms: Some(UniformBlock {
                binding,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(with(0).merge(with(0)).is_ok());
        assert!(with(0).merge(with(1)).is_err());
    }
}
