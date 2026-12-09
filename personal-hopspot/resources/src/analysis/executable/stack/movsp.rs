use std::collections::BTreeMap;

use super::StackMetadataError;
use crate::analysis::executable::architecture::DecodedInstruction;
use crate::analysis::executable::FunctionBoundary;

const MOVSP: &str = "movsp";
const STACK_POINTER: &str = "a1";
const STACK_ALIGNMENT_BYTES: i32 = 16;
const IMMEDIATE_ADDITIONS: [&str; 3] = ["addi", "addi.n", "addmi"];

#[derive(Debug, PartialEq, Eq)]
enum MovspAdjustment {
    Aligned,
    Misaligned { bytes: i32 },
    Unresolved,
}

#[derive(Debug, PartialEq, Eq)]
struct MovspSite<'a> {
    function: &'a str,
    adjustment: MovspAdjustment,
}

pub(super) fn verify_alignment(
    functions: &[FunctionBoundary],
    instructions: &[DecodedInstruction],
) -> Result<u64, StackMetadataError> {
    let mut aligned = 0;
    let mut unresolved = 0;
    let mut misaligned = 0;
    let mut first_misaligned = None;
    for (address, site) in stack_pointer_moves(functions, instructions)? {
        match site.adjustment {
            MovspAdjustment::Aligned => aligned += 1,
            MovspAdjustment::Unresolved => unresolved += 1,
            MovspAdjustment::Misaligned { bytes } => {
                misaligned += 1;
                first_misaligned.get_or_insert((address, site.function, bytes));
            }
        }
    }
    match first_misaligned {
        None => Ok(unresolved),
        Some((address, function, bytes)) => Err(StackMetadataError::MisalignedStackAdjustment {
            misaligned,
            aligned,
            unresolved,
            function: function.to_string(),
            address,
            bytes,
        }),
    }
}

fn stack_pointer_moves<'a>(
    functions: &'a [FunctionBoundary],
    instructions: &[DecodedInstruction],
) -> Result<BTreeMap<u64, MovspSite<'a>>, StackMetadataError> {
    let mut ordered = instructions.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|instruction| instruction.address);
    let mut inspected = 0;
    let mut sites = BTreeMap::new();
    for function in functions {
        let start =
            ordered.partition_point(|instruction| instruction.address < function.range.start());
        let end = ordered.partition_point(|instruction| instruction.address < function.range.end());
        let body = &ordered[start..end];
        inspected += body.len();
        for (index, instruction) in body.iter().enumerate() {
            if instruction.mnemonic != MOVSP || sites.contains_key(&instruction.address) {
                continue;
            }
            let [destination, source] = operands(instruction)?;
            if destination != STACK_POINTER {
                continue;
            }
            let previous = index
                .checked_sub(1)
                .map(|previous| body[previous])
                .filter(|previous| previous.end() == instruction.address);
            let site = MovspSite {
                function: &function.name,
                adjustment: adjustment(previous, source)?,
            };
            sites.insert(instruction.address, site);
        }
    }
    if inspected == 0 {
        return Err(StackMetadataError::NoFunctionInstructions);
    }
    Ok(sites)
}

fn adjustment(
    previous: Option<&DecodedInstruction>,
    source: &str,
) -> Result<MovspAdjustment, StackMetadataError> {
    let Some(previous) =
        previous.filter(|previous| IMMEDIATE_ADDITIONS.contains(&previous.mnemonic.as_str()))
    else {
        return Ok(MovspAdjustment::Unresolved);
    };
    let [destination, base, immediate] = operands(previous)?;
    if destination != source || base != STACK_POINTER {
        return Ok(MovspAdjustment::Unresolved);
    }
    let bytes = immediate
        .parse::<i32>()
        .map_err(|_| unparseable(previous))?;
    if bytes % STACK_ALIGNMENT_BYTES == 0 {
        Ok(MovspAdjustment::Aligned)
    } else {
        Ok(MovspAdjustment::Misaligned { bytes })
    }
}

fn operands<const COUNT: usize>(
    instruction: &DecodedInstruction,
) -> Result<[&str; COUNT], StackMetadataError> {
    let operands = instruction
        .operands
        .split(',')
        .map(str::trim)
        .collect::<Vec<_>>();
    match <[&str; COUNT]>::try_from(operands) {
        Ok(operands) if operands.iter().all(|operand| !operand.is_empty()) => Ok(operands),
        Ok(_) | Err(_) => Err(unparseable(instruction)),
    }
}

fn unparseable(instruction: &DecodedInstruction) -> StackMetadataError {
    StackMetadataError::UnparseableStackAdjustment {
        address: instruction.address,
        instruction: format!("{} {}", instruction.mnemonic, instruction.operands),
    }
}

#[cfg(test)]
mod tests {
    use personal_hopspot_memory::{AddressRange, ProcessorArchitecture};

    use super::*;
    use crate::analysis::executable::architecture::adapter_for;

    const CALLER: &str = "call_fifteen_arguments";
    // ESP Rust 1.95.0.0, `-C force-frame-pointers=yes`, a 15-argument extern call.
    const FORCED_FRAME_POINTER_CALL: &str = "
  37:\ta7a9      \ts32i.n\ta10, a7, 40
  39:\tdcc182        \taddi\ta8, a1, -36
  3c:\t001810        \tmovsp\ta1, a8
  3f:\t81a9      \ts32i.n\ta10, a1, 32
  70:\t0008e0        \tcallx8\ta8
  73:\t24c182        \taddi\ta8, a1, 36
  76:\t001810        \tmovsp\ta1, a8
  79:\t0a2d      \tmov.n\ta2, a10
";
    // Heltec V4 firmware built with forced frame pointers.
    const ALIGNED_CALL_FRAME: &str = "
420bd3b5:\t63b9      \ts32i.n\ta11, a3, 24
420bd3b7:\te0c182        \taddi\ta8, a1, -32
420bd3ba:\t001810        \tmovsp\ta1, a8
420bd3bd:\tf798      \tl32i.n\ta9, a7, 60
";
    // Heltec V4 firmware: a variable-length allocation in the prebuilt Wi-Fi library.
    const REGISTER_COMPUTED_ADJUSTMENT: &str = "
4220399b:\t419490        \tsrli\ta9, a9, 4
4220399e:\t1199c0        \tslli\ta9, a9, 4
422039a1:\tc09190        \tsub\ta9, a1, a9
422039a4:\t001910        \tmovsp\ta1, a9
";
    // Heltec V4 firmware: literal-pool bytes that objdump decodes between functions.
    const LITERAL_POOL_NOISE: &str = "
420fe9b9:\t000011        \tl32r\ta1, 420be9bc
420fe9bc:\t001110        \tmovsp\ta1, a1
";

    #[test]
    fn non_multiple_of_sixteen_call_frames_fail_with_every_classification_counted() {
        let functions = [function(CALLER, 0x0, 0x7d)];
        let instructions = decode(FORCED_FRAME_POINTER_CALL);

        assert_eq!(
            stack_pointer_moves(&functions, &instructions),
            Ok(BTreeMap::from([
                (
                    0x3c,
                    site(CALLER, MovspAdjustment::Misaligned { bytes: -36 })
                ),
                (
                    0x76,
                    site(CALLER, MovspAdjustment::Misaligned { bytes: 36 })
                ),
            ]))
        );
        assert_eq!(
            verify_alignment(&functions, &instructions),
            Err(StackMetadataError::MisalignedStackAdjustment {
                misaligned: 2,
                aligned: 0,
                unresolved: 0,
                function: CALLER.to_string(),
                address: 0x3c,
                bytes: -36,
            })
        );
    }

    #[test]
    fn multiple_of_sixteen_call_frames_pass() {
        let functions = [function("offer_to_pacer", 0x420b_d090, 0x420b_d55f)];
        let instructions = decode(ALIGNED_CALL_FRAME);

        assert_eq!(
            stack_pointer_moves(&functions, &instructions),
            Ok(BTreeMap::from([(
                0x420b_d3ba,
                site("offer_to_pacer", MovspAdjustment::Aligned)
            )]))
        );
        assert_eq!(verify_alignment(&functions, &instructions), Ok(0));
    }

    #[test]
    fn register_computed_adjustments_remain_unresolved() {
        let functions = [function("ppCalTkipMic", 0x4220_3978, 0x4220_3a70)];
        let instructions = decode(REGISTER_COMPUTED_ADJUSTMENT);

        assert_eq!(
            stack_pointer_moves(&functions, &instructions),
            Ok(BTreeMap::from([(
                0x4220_39a4,
                site("ppCalTkipMic", MovspAdjustment::Unresolved)
            )]))
        );
        assert_eq!(verify_alignment(&functions, &instructions), Ok(1));
    }

    #[test]
    fn evidence_without_function_instructions_fails() {
        let functions = [function(CALLER, 0x0, 0x7d)];
        for output in ["", "objdump: unrecognised file format", LITERAL_POOL_NOISE] {
            assert_eq!(
                verify_alignment(&functions, &decode(output)),
                Err(StackMetadataError::NoFunctionInstructions),
                "{output:?}"
            );
        }
        assert_eq!(
            verify_alignment(&functions, &decode("  3c:\t001810        \tmovsp\ta1")),
            Err(StackMetadataError::UnparseableStackAdjustment {
                address: 0x3c,
                instruction: "movsp a1".to_string(),
            })
        );
    }

    fn decode(output: &str) -> Vec<DecodedInstruction> {
        let adapter = adapter_for(ProcessorArchitecture::XtensaEsp32S3);
        output
            .lines()
            .filter_map(|line| adapter.decoded_instruction(line))
            .collect()
    }

    fn function(name: &str, start: u64, end: u64) -> FunctionBoundary {
        FunctionBoundary {
            name: name.to_string(),
            range: AddressRange::new(start, end),
            fingerprint: String::new(),
            is_embassy_task_poll: false,
        }
    }

    fn site(function: &str, adjustment: MovspAdjustment) -> MovspSite<'_> {
        MovspSite {
            function,
            adjustment,
        }
    }
}
