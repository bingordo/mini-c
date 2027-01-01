//! Deterministic source-side planning for GNU multi-alternative GP outputs.
//!
//! GNU output '=' applies to the whole alternative list. Per-alternative
//! '&' modifies early-clobber. We select ONE common alternative index for
//! both outputs and the input, never independently by operand and never by
//! decoding the instruction template. A checked GP alternative is lowered to
//! the existing dual-definition machine operation. Alternatives that require
//! an unsupported memory machine binder remain unselected; malformed input
//! syntax and mismatched alternative counts fail closed.
//!
//! This is source admission, not a machine register assignment. The compiler
//! independently checks normalized roles at the TypeId boundary.

/// Parse a GNU numeric matching constraint as a nonempty ASCII decimal
/// sequence naming an output index. A leading sign, whitespace, radix prefix
/// or other spelling is not a numeric tie.
pub fn matching_constraint_index(text:&str)->Option<usize> {
    if text.is_empty() || !text.bytes().all(|b|b.is_ascii_digit()) {
        return None;
    }
    text.parse::<usize>().ok()
}

/// Source roles of a selected two-result GP alternative.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DualGpOutputPlan {
    pub early_clobber: [bool;2],
    /// Zero-based index shared by every GNU source operand.
    pub alternative:usize,
    /// GNU matching input "0" or "1" names this output; None is "r".
    pub input_tie:Option<u8>,
}

impl DualGpOutputPlan {
    /// Return the exact existing checked-machine output constraint for index.
    pub fn output_constraint(self,index:usize)->&'static str {
        if self.early_clobber[index] {"=&r"} else {"=r"}
    }
    /// Return the selected independent or matching GNU input role.
    pub fn input_constraint(self)->&'static str {
        match self.input_tie {
            None=>"r",
            Some(0)=>"0",
            Some(1)=>"1",
            _=>unreachable!("source planner only selects output indices 0 or 1"),
        }
    }
}

/// Select the earliest fully compatible GP register alternative.
///
/// Output alternatives have global '=' followed by comma-separated 'r',
/// '&r', or 'm'. The 'm' option is allowed to remain *unselected* only;
/// it never authorizes memory emission. An input has a corresponding 'r',
/// '0' or '1' alternative. Numeric ties require a non-early GP output at
/// that index, and the target must stage the input into that very output.
/// The alternative list widths must match;
/// empty, malformed and unsupported combinations fail closed.
pub fn plan_dual_gp(outputs:&[&str],inputs:&[&str])->Option<DualGpOutputPlan> {
    if outputs.len()!=2 || inputs.len()!=1 {return None;}
    let output_modes=outputs.iter().map(|source|{
        let tail=source.strip_prefix('=')?;
        let modes=tail.split(',').collect::<Vec<_>>();
        if modes.is_empty() ||
            modes.iter().any(|m|!matches!(*m,"r"|"&r"|"m")) {
            return None;
        }
        Some(modes)
    }).collect::<Option<Vec<_>>>()?;
    let input_modes=inputs[0].split(',').collect::<Vec<_>>();
    let count=input_modes.len();
    if count==0 || output_modes.iter().any(|m|m.len()!=count)
        || input_modes.iter().any(|m|*m!="r" && matching_constraint_index(m).is_none())
    {
        return None;
    }
    (0..count).find_map(|alternative|{
        let role=|text:&str|match text {
            "r"=>Some(false),
            "&r"=>Some(true),
            _=>None,
        };
        let early_clobber=[
            role(output_modes[0][alternative])?,
            role(output_modes[1][alternative])?,
        ];
        let input_tie=match input_modes[alternative] {
            "r"=>None,
            role=>{
                let index=matching_constraint_index(role)?;
                if index>=outputs.len() || index>u8::MAX as usize {return None;}
                Some(index as u8)
            }
        };
        if input_tie.is_some_and(|i|early_clobber[i as usize]) {
            return None;
        }
        Some(DualGpOutputPlan {
            early_clobber,alternative,input_tie,
        })
    })
}


/// Selected GP output-group roles. This source-only plan has no artificial
/// operand cap: the target later checks simultaneous physical register demand.
#[derive(Clone,Debug,Eq,PartialEq)]
pub struct GpOutputGroupPlan {
    pub early_clobber:Vec<bool>,
    pub alternative:usize,
    pub input_tie:Option<usize>,
}
impl GpOutputGroupPlan {
    /// Return the checked write-only GP constraint at this output position.
    pub fn output_constraint(&self,index:usize)->&'static str {
        if self.early_clobber[index] {"=&r"} else {"=r"}
    }
    /// Return the independent or numeric matching input constraint.
    pub fn input_constraint(&self)->String {
        self.input_tie.map_or_else(||"r".into(),|n|n.to_string())
    }
}

/// Choose one complete executable GP alternative for a group of 3+ outputs.
/// The source grammar accepts any group size; only a selected 'r'/'&r'
/// alternative is lowered. Numeric ties require a non-early result and
/// must be staged into the very same physical output register downstream.
pub fn plan_gp_output_group(outputs:&[&str],inputs:&[&str])->Option<GpOutputGroupPlan> {
    if outputs.len()<3 || inputs.len()!=1 {return None;}
    let out=outputs.iter().map(|s|{
        let tail=s.strip_prefix('=')?;
        let modes=tail.split(',').collect::<Vec<_>>();
        if modes.iter().any(|mode|!matches!(*mode,"r"|"&r"|"m")) {
            return None;
        }
        Some(modes)
    }).collect::<Option<Vec<_>>>()?;
    let input=inputs[0].split(',').collect::<Vec<_>>();
    if out.iter().any(|options|options.len()!=input.len())
        || input.iter().any(|role|*role!="r"
            && matching_constraint_index(role).is_none())
    {
        return None;
    }
    (0..input.len()).find_map(|alternative|{
        let early_clobber=out.iter().map(|options|match options[alternative]{
            "r"=>Some(false),"&r"=>Some(true),_=>None,
        }).collect::<Option<Vec<_>>>()?;
        let input_tie=if input[alternative]=="r"{None}
            else{Some(matching_constraint_index(input[alternative])?)};
        if input_tie.is_some_and(|index|
            index>=outputs.len() || early_clobber[index]) {return None;}
        Some(GpOutputGroupPlan{early_clobber,alternative,input_tie})
    })
}

/// GCC x86 fixed-register constraint letter to architectural register
/// number. Only letters with a reviewed native lowering are admitted;
/// every other letter fails closed.
pub fn fixed_register_number(letter:u8)->Option<u8> {
    Some(match letter {
        b'a'=>0, // rax/eax
        b'c'=>1, // rcx/ecx
        b'd'=>2, // rdx/edx
        b'b'=>3, // rbx/ebx
        b'S'=>6, // rsi/esi
        b'D'=>7, // rdi/edi
        _=>return None,
    })
}

/// Per-input role resolved by a fixed-register group plan.
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum FixedRegisterInput {
    /// Independent input constrained to a fixed register letter.
    Register(u8),
    /// GNU numeric matching constraint tying the input to the fixed
    /// register of the named output.
    Tie(usize),
}

/// Selected fixed-register output group with resolved input roles.
///
/// This is source admission for the reviewed tied fixed-register form:
/// each output binds one distinct fixed register, and each input either
/// names a fixed register directly or ties to the register of a
/// non-early-clobber output. The compiler independently re-checks the
/// exact machine contract at lowering; unsupported letters, duplicate
/// output registers, dangling or early-clobber ties, and inputs that
/// would share one physical register all fail closed.
#[derive(Clone,Debug,Eq,PartialEq)]
pub struct FixedRegisterGroupPlan {
    /// Architectural register number for each output, in operand order.
    pub output_registers:Vec<u8>,
    pub early_clobber:Vec<bool>,
    /// Resolved role for each input, in operand order.
    pub inputs:Vec<FixedRegisterInput>,
}

impl FixedRegisterGroupPlan {
    /// Physical register this input must be staged into.
    pub fn input_register(&self,index:usize)->u8 {
        match self.inputs[index] {
            FixedRegisterInput::Register(register)=>register,
            FixedRegisterInput::Tie(output)=>self.output_registers[output],
        }
    }
    /// Reviewed x86-64 `cpuid` operand contract (#7051, #10550): the four
    /// outputs bind EAX/EBX/ECX/EDX in operand order with no early
    /// clobber, and the inputs stage the leaf in EAX with an optional
    /// subleaf in ECX. GCC's cpuid.h spells these inputs as numeric
    /// matching constraints (`"0" (__ext)`, `"2" (count)`) that tie each
    /// input to the output sharing its register; the reviewed bootstrap
    /// form spells the same two registers as independent `"a"`/`"c"`
    /// letters. Both spellings resolve through this one checked plan, so
    /// admission is decided by constraint semantics, not template text.
    pub fn is_reviewed_cpuid(&self)->bool {
        if self.output_registers!=[0,3,1,2]
            || self.early_clobber.iter().any(|early|*early)
        {
            return false;
        }
        match self.inputs.as_slice() {
            // Reviewed two-input bootstrap form: independent letters.
            [FixedRegisterInput::Register(leaf),FixedRegisterInput::Register(subleaf)]=>{
                *leaf==0 && *subleaf==1
            }
            // Tied form: every input is a numeric matching constraint and
            // the resolved registers are exactly EAX, optionally ECX.
            _=>{
                if !self.inputs.iter().all(|role|
                    matches!(role,FixedRegisterInput::Tie(_)))
                {
                    return false;
                }
                let registers=(0..self.inputs.len())
                    .map(|index|self.input_register(index))
                    .collect::<Vec<_>>();
                registers==[0] || registers==[0,1]
            }
        }
    }
}

/// Select one complete fixed-register group for the reviewed tied form.
///
/// Outputs are `=L` or `=&L` with a single supported fixed-register
/// letter and pairwise distinct registers. Inputs are either a supported
/// letter or a decimal matching constraint naming a non-early-clobber
/// output; two inputs may never resolve to the same physical register.
/// An independent input may share a register with an output (the input
/// is consumed before the result is written), matching GNU semantics.
/// Empty, malformed, and unsupported combinations fail closed.
pub fn plan_fixed_register_group(
    outputs:&[&str],inputs:&[&str]
)->Option<FixedRegisterGroupPlan> {
    if outputs.len()<2 {return None;}
    let mut output_registers=Vec::with_capacity(outputs.len());
    let mut early_clobber=Vec::with_capacity(outputs.len());
    for source in outputs {
        let tail=source.strip_prefix('=')?;
        let (letter,early)=match tail.strip_prefix('&') {
            Some(rest)=>(rest,true),
            None=>(tail,false),
        };
        if letter.len()!=1 {return None;}
        let register=fixed_register_number(letter.as_bytes()[0])?;
        if output_registers.contains(&register) {return None;}
        output_registers.push(register);
        early_clobber.push(early);
    }
    let mut resolved=Vec::with_capacity(inputs.len());
    let mut used=Vec::with_capacity(inputs.len());
    for source in inputs {
        let bytes=source.as_bytes();
        let role=if let Some(output)=matching_constraint_index(source) {
            FixedRegisterInput::Tie(output)
        } else if bytes.len()==1 {
            FixedRegisterInput::Register(fixed_register_number(bytes[0])?)
        } else {
            return None;
        };
        let register=match role {
            FixedRegisterInput::Register(register)=>register,
            FixedRegisterInput::Tie(output)=>{
                if output>=outputs.len() || early_clobber[output] {return None;}
                output_registers[output]
            }
        };
        if used.contains(&register) {return None;}
        used.push(register);
        resolved.push(role);
    }
    Some(FixedRegisterGroupPlan {
        output_registers,early_clobber,inputs:resolved,
    })
}
