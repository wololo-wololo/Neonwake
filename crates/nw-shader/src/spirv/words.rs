// SPDX-License-Identifier: GPL-2.0-only

//! SPIR-V binary encoding: instruction words and the enumerant values the
//! emitter uses. Values are from the SPIR-V 1.6 specification (revision 4) and
//! the GLSL.std.450 extended instruction set, version 1.00 revision 4, both
//! published by Khronos. Only the numbers are taken from them.

pub const MAGIC: u32 = 0x0723_0203;
pub const VERSION_1_6: u32 = 0x0001_0600;

/// Opcodes.
pub mod op {
    pub const EXTENSION: u16 = 10;
    pub const EXT_INST_IMPORT: u16 = 11;
    pub const EXT_INST: u16 = 12;
    pub const MEMORY_MODEL: u16 = 14;
    pub const ENTRY_POINT: u16 = 15;
    pub const EXECUTION_MODE: u16 = 16;
    pub const CAPABILITY: u16 = 17;
    pub const TYPE_VOID: u16 = 19;
    pub const TYPE_BOOL: u16 = 20;
    pub const TYPE_INT: u16 = 21;
    pub const TYPE_FLOAT: u16 = 22;
    pub const TYPE_VECTOR: u16 = 23;
    pub const TYPE_ARRAY: u16 = 28;
    pub const TYPE_RUNTIME_ARRAY: u16 = 29;
    pub const TYPE_STRUCT: u16 = 30;
    pub const TYPE_POINTER: u16 = 32;
    pub const TYPE_FUNCTION: u16 = 33;
    pub const CONSTANT_TRUE: u16 = 41;
    pub const CONSTANT_FALSE: u16 = 42;
    pub const CONSTANT: u16 = 43;
    pub const CONSTANT_NULL: u16 = 46;
    pub const FUNCTION: u16 = 54;
    pub const FUNCTION_END: u16 = 56;
    pub const FUNCTION_CALL: u16 = 57;
    pub const VARIABLE: u16 = 59;
    pub const LOAD: u16 = 61;
    pub const STORE: u16 = 62;
    pub const ACCESS_CHAIN: u16 = 65;
    pub const ARRAY_LENGTH: u16 = 68;
    pub const DECORATE: u16 = 71;
    pub const MEMBER_DECORATE: u16 = 72;
    pub const VECTOR_SHUFFLE: u16 = 79;
    pub const COMPOSITE_CONSTRUCT: u16 = 80;
    pub const COMPOSITE_EXTRACT: u16 = 81;
    pub const COMPOSITE_INSERT: u16 = 82;
    pub const COPY_OBJECT: u16 = 83;
    pub const CONVERT_F_TO_U: u16 = 109;
    pub const CONVERT_F_TO_S: u16 = 110;
    pub const CONVERT_S_TO_F: u16 = 111;
    pub const CONVERT_U_TO_F: u16 = 112;
    pub const U_CONVERT: u16 = 113;
    pub const S_CONVERT: u16 = 114;
    pub const BITCAST: u16 = 124;
    pub const S_NEGATE: u16 = 126;
    pub const I_ADD: u16 = 128;
    pub const I_SUB: u16 = 130;
    pub const I_MUL: u16 = 132;
    pub const U_DIV: u16 = 134;
    pub const U_MOD: u16 = 137;
    pub const I_ADD_CARRY: u16 = 149;
    pub const I_SUB_BORROW: u16 = 150;
    pub const U_MUL_EXTENDED: u16 = 151;
    pub const S_MUL_EXTENDED: u16 = 152;
    pub const LOGICAL_EQUAL: u16 = 164;
    pub const LOGICAL_NOT_EQUAL: u16 = 165;
    pub const LOGICAL_OR: u16 = 166;
    pub const LOGICAL_AND: u16 = 167;
    pub const LOGICAL_NOT: u16 = 168;
    pub const SELECT: u16 = 169;
    pub const I_EQUAL: u16 = 170;
    pub const I_NOT_EQUAL: u16 = 171;
    pub const U_GREATER_THAN: u16 = 172;
    pub const S_GREATER_THAN: u16 = 173;
    pub const U_GREATER_THAN_EQUAL: u16 = 174;
    pub const S_GREATER_THAN_EQUAL: u16 = 175;
    pub const U_LESS_THAN: u16 = 176;
    pub const S_LESS_THAN: u16 = 177;
    pub const U_LESS_THAN_EQUAL: u16 = 178;
    pub const S_LESS_THAN_EQUAL: u16 = 179;
    pub const F_ORD_LESS_THAN: u16 = 184;
    pub const F_ORD_GREATER_THAN_EQUAL: u16 = 190;
    pub const SHIFT_RIGHT_LOGICAL: u16 = 194;
    pub const SHIFT_RIGHT_ARITHMETIC: u16 = 195;
    pub const SHIFT_LEFT_LOGICAL: u16 = 196;
    pub const BITWISE_OR: u16 = 197;
    pub const BITWISE_XOR: u16 = 198;
    pub const BITWISE_AND: u16 = 199;
    pub const NOT: u16 = 200;
    pub const BIT_FIELD_INSERT: u16 = 201;
    pub const BIT_FIELD_S_EXTRACT: u16 = 202;
    pub const BIT_FIELD_U_EXTRACT: u16 = 203;
    pub const BIT_REVERSE: u16 = 204;
    pub const BIT_COUNT: u16 = 205;
    pub const CONTROL_BARRIER: u16 = 224;
    pub const ATOMIC_LOAD: u16 = 227;
    pub const ATOMIC_STORE: u16 = 228;
    pub const ATOMIC_COMPARE_EXCHANGE: u16 = 230;
    pub const ATOMIC_I_ADD: u16 = 234;
    pub const ATOMIC_I_SUB: u16 = 235;
    pub const ATOMIC_OR: u16 = 241;
    pub const PHI: u16 = 245;
    pub const LOOP_MERGE: u16 = 246;
    pub const SELECTION_MERGE: u16 = 247;
    pub const LABEL: u16 = 248;
    pub const BRANCH: u16 = 249;
    pub const BRANCH_CONDITIONAL: u16 = 250;
    pub const RETURN: u16 = 253;
    pub const GROUP_NON_UNIFORM_ELECT: u16 = 333;
    pub const GROUP_NON_UNIFORM_BROADCAST_FIRST: u16 = 338;
    pub const GROUP_NON_UNIFORM_BALLOT: u16 = 339;
    pub const GROUP_NON_UNIFORM_SHUFFLE: u16 = 345;
    pub const GROUP_NON_UNIFORM_QUAD_BROADCAST: u16 = 365;
    pub const DEMOTE_TO_HELPER_INVOCATION: u16 = 5380;
    pub const SET_MESH_OUTPUTS_EXT: u16 = 5295;
}

/// GLSL.std.450 instruction numbers.
pub mod glsl {
    pub const ROUND_EVEN: u32 = 2;
    pub const TRUNC: u32 = 3;
    pub const FLOOR: u32 = 8;
    pub const CEIL: u32 = 9;
    pub const U_MIN: u32 = 38;
    pub const S_MIN: u32 = 39;
    pub const U_MAX: u32 = 41;
    pub const S_MAX: u32 = 42;
    pub const FIND_I_LSB: u32 = 73;
    pub const FIND_S_MSB: u32 = 74;
    pub const FIND_U_MSB: u32 = 75;
}

pub mod capability {
    pub const SHADER: u32 = 1;
    pub const INT64: u32 = 11;
    pub const GROUP_NON_UNIFORM: u32 = 61;
    pub const GROUP_NON_UNIFORM_BALLOT: u32 = 64;
    pub const GROUP_NON_UNIFORM_SHUFFLE: u32 = 65;
    pub const GROUP_NON_UNIFORM_QUAD: u32 = 68;
    pub const SIGNED_ZERO_INF_NAN_PRESERVE: u32 = 4466;
    pub const ROUNDING_MODE_RTE: u32 = 4467;
    pub const FRAGMENT_BARYCENTRIC_KHR: u32 = 5284;
    pub const DEMOTE_TO_HELPER_INVOCATION: u32 = 5379;
    pub const QUAD_CONTROL_KHR: u32 = 5087;
    pub const MESH_SHADING_EXT: u32 = 5283;
}

pub mod decoration {
    pub const BLOCK: u32 = 2;
    pub const ARRAY_STRIDE: u32 = 6;
    pub const BUILT_IN: u32 = 11;
    pub const FLAT: u32 = 14;
    pub const ALIASED: u32 = 20;
    pub const VOLATILE: u32 = 21;
    pub const LOCATION: u32 = 30;
    pub const BINDING: u32 = 33;
    pub const DESCRIPTOR_SET: u32 = 34;
    pub const OFFSET: u32 = 35;
    pub const PER_VERTEX_KHR: u32 = 5285;
    pub const PER_PRIMITIVE_EXT: u32 = 5271;
}

pub mod builtin {
    pub const POSITION: u32 = 0;
    pub const FRAG_COORD: u32 = 15;
    pub const HELPER_INVOCATION: u32 = 23;
    pub const WORKGROUP_ID: u32 = 26;
    // LocalInvocationId (27), GlobalInvocationId (28) and LocalInvocationIndex
    // (29) are never read: guest ids come from the subgroup built-ins.
    pub const SUBGROUP_SIZE: u32 = 36;
    pub const SUBGROUP_ID: u32 = 40;
    pub const SUBGROUP_LOCAL_INVOCATION_ID: u32 = 41;
    pub const VERTEX_INDEX: u32 = 42;
    pub const INSTANCE_INDEX: u32 = 43;
    pub const BARY_COORD_KHR: u32 = 5286;
    pub const BARY_COORD_NO_PERSP_KHR: u32 = 5287;
    pub const PRIMITIVE_LINE_INDICES_EXT: u32 = 5295;
    pub const PRIMITIVE_TRIANGLE_INDICES_EXT: u32 = 5296;
    pub const CULL_PRIMITIVE_EXT: u32 = 5299;
}

pub mod storage {
    pub const INPUT: u32 = 1;
    pub const OUTPUT: u32 = 3;
    pub const WORKGROUP: u32 = 4;
    pub const PRIVATE: u32 = 6;
    pub const FUNCTION: u32 = 7;
    pub const STORAGE_BUFFER: u32 = 12;
}

pub const EXECUTION_MODEL_VERTEX: u32 = 0;
pub const EXECUTION_MODEL_FRAGMENT: u32 = 4;
pub const EXECUTION_MODEL_GL_COMPUTE: u32 = 5;
pub const EXECUTION_MODEL_MESH_EXT: u32 = 5365;
pub const EXECUTION_MODE_OUTPUT_VERTICES: u32 = 26;
pub const EXECUTION_MODE_OUTPUT_LINES_EXT: u32 = 5269;
pub const EXECUTION_MODE_OUTPUT_PRIMITIVES_EXT: u32 = 5270;
pub const EXECUTION_MODE_OUTPUT_TRIANGLES_EXT: u32 = 5298;
pub const EXECUTION_MODE_ORIGIN_UPPER_LEFT: u32 = 7;
pub const EXECUTION_MODE_LOCAL_SIZE: u32 = 17;
pub const EXECUTION_MODE_DENORM_PRESERVE: u32 = 4459;
pub const EXECUTION_MODE_SIGNED_ZERO_INF_NAN_PRESERVE: u32 = 4461;
pub const EXECUTION_MODE_ROUNDING_MODE_RTE: u32 = 4462;
pub const EXECUTION_MODE_QUAD_DERIVATIVES: u32 = 5088;
pub const EXECUTION_MODE_REQUIRE_FULL_QUADS: u32 = 5089;
pub const EXECUTION_MODE_MAXIMALLY_RECONVERGES: u32 = 6023;
pub const ADDRESSING_LOGICAL: u32 = 0;
pub const MEMORY_MODEL_GLSL450: u32 = 1;
pub const SCOPE_DEVICE: u32 = 1;
pub const SCOPE_WORKGROUP: u32 = 2;
pub const SCOPE_SUBGROUP: u32 = 3;
pub const SEMANTICS_RELAXED: u32 = 0;
pub const SEMANTICS_ACQUIRE_RELEASE: u32 = 0x8;
pub const SEMANTICS_WORKGROUP_MEMORY: u32 = 0x100;
pub const CONTROL_NONE: u32 = 0;

/// Largest id bound every consumer must accept (the universal limit).
pub const MAX_ID_BOUND: u32 = 0x3F_FFFF;

/// Most operands an instruction can have: its word count is 16 bits.
pub const MAX_OPERANDS: usize = 0xFFFE;

/// Appends one instruction. Callers bound the operand count below
/// [`MAX_OPERANDS`]; `debug_assert` documents that.
pub fn inst(out: &mut Vec<u32>, opcode: u16, operands: &[u32]) {
    debug_assert!(operands.len() <= MAX_OPERANDS);
    out.push(((operands.len() as u32 + 1) << 16) | u32::from(opcode));
    out.extend_from_slice(operands);
}

/// A nul-terminated UTF-8 literal string, padded to whole words.
pub fn string(text: &str) -> Vec<u32> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruction_word_count_includes_the_opcode_word() {
        let mut out = Vec::new();
        inst(&mut out, op::I_ADD, &[1, 2, 3, 4]);
        assert_eq!(out, [(5 << 16) | 128, 1, 2, 3, 4]);
    }

    #[test]
    fn strings_are_nul_terminated_and_padded() {
        assert_eq!(string("main"), [u32::from_le_bytes(*b"main"), 0]);
        assert_eq!(string("abc"), [u32::from_le_bytes(*b"abc\0")]);
        assert_eq!(string(""), [0]);
    }
}
