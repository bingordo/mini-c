//! Portable bit-manipulation builtins execute independently of x86 ISA selection.
use mini_c_cranelift::compile_source;
use std::{fs,process::Command};

#[test]
fn portable_bitmanip_builtins_match_independent_c_oracle() {
    let source=r#"
      unsigned pdep32(unsigned x,unsigned m){return __builtin_pdep32(x,m);}
      unsigned pext32(unsigned x,unsigned m){return __builtin_pext32(x,m);}
      unsigned long pdep64(unsigned long x,unsigned long m){return __builtin_pdep64(x,m);}
      unsigned long pext64(unsigned long x,unsigned long m){return __builtin_pext64(x,m);}
      unsigned bextr32(unsigned x,unsigned s,unsigned n){return __builtin_bextr32(x,s,n);}
      unsigned long bextr64(unsigned long x,unsigned long s,unsigned long n){return __builtin_bextr64(x,s,n);}
      unsigned bzhi32(unsigned x,unsigned n){return __builtin_bzhi32(x,n);}
      unsigned long bzhi64(unsigned long x,unsigned long n){return __builtin_bzhi64(x,n);}
    "#;
    let object=compile_source(source).unwrap();
    let dir=std::env::temp_dir().join(format!("minic-bitmanip-{}-{}",
        std::process::id(),std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"),object).unwrap();
    fs::write(dir.join("oracle.c"),r#"
      #include <assert.h>
      #include <stdint.h>
      uint32_t pdep32(uint32_t,uint32_t),pext32(uint32_t,uint32_t);
      unsigned long pdep64(unsigned long,unsigned long),pext64(unsigned long,unsigned long);
      uint32_t bextr32(uint32_t,uint32_t,uint32_t),bzhi32(uint32_t,uint32_t);
      unsigned long bextr64(unsigned long,unsigned long,unsigned long),bzhi64(unsigned long,unsigned long);
      static uint64_t dep(uint64_t x,uint64_t m,unsigned bits){
        uint64_t r=0,b=1;
        for(unsigned i=0;i<bits;i++,m>>=1) if(m&1){if(x&b)r|=UINT64_C(1)<<i;b<<=1;}
        return bits==32?(uint32_t)r:r;
      }
      static uint64_t ext(uint64_t x,uint64_t m,unsigned bits){
        uint64_t r=0,b=1;
        for(unsigned i=0;i<bits;i++,m>>=1) if(m&1){if(x&(UINT64_C(1)<<i))r|=b;b<<=1;}
        return bits==32?(uint32_t)r:r;
      }
      static uint64_t range(uint64_t x,uint64_t s,uint64_t n,unsigned bits){
        if(s>=bits||!n)return 0;
        uint64_t rem=bits-s,t=n<rem?n:rem;
        uint64_t mask=t==64?UINT64_MAX:((UINT64_C(1)<<t)-1);
        return (x>>s)&mask;
      }
      int main(void){
        uint64_t x=UINT64_C(0x123456789abcdef0),m=UINT64_C(0xf0f00ff033cc55aa);
        for(unsigned i=0;i<257;i++){
          x=x*UINT64_C(6364136223846793005)+1;
          m=m*UINT64_C(1442695040888963407)+33;
          assert(pdep32((uint32_t)x,(uint32_t)m)==(uint32_t)dep(x,m,32));
          assert(pext32((uint32_t)x,(uint32_t)m)==(uint32_t)ext(x,m,32));
          assert(pdep64(x,m)==dep(x,m,64)); assert(pext64(x,m)==ext(x,m,64));
          unsigned s=i%80,n=(i*7)%96;
          assert(bextr32((uint32_t)x,s,n)==(uint32_t)range((uint32_t)x,s,n,32));
          assert(bextr64(x,s,n)==range(x,s,n,64));
          assert(bzhi32((uint32_t)x,n)==(uint32_t)range((uint32_t)x,0,n,32));
          assert(bzhi64(x,n)==range(x,0,n,64));
        }
        return 0;
      }
    "#).unwrap();
    let link=Command::new("cc").current_dir(&dir)
        .args(["-O2","oracle.c","native.o","-o","oracle"]).output().unwrap();
    assert!(link.status.success(),"{}",String::from_utf8_lossy(&link.stderr));
    assert!(Command::new(dir.join("oracle")).status().unwrap().success());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pext_pdep_edge_masks_constant_paths_and_operand_evaluation_match_c_oracle() {
    let source=r#"
      unsigned long pext64_c(unsigned long x,unsigned long m){return __builtin_pext64(x,m);}
      unsigned long pdep64_c(unsigned long x,unsigned long m){return __builtin_pdep64(x,m);}
      unsigned pext32_c(unsigned x,unsigned m){return __builtin_pext32(x,m);}
      unsigned pdep32_c(unsigned x,unsigned m){return __builtin_pdep32(x,m);}
      unsigned long pext64_mask0(unsigned long x){return __builtin_pext64(x,0UL);}
      unsigned long pdep64_mask0(unsigned long x){return __builtin_pdep64(x,0UL);}
      unsigned long pext64_maskall(unsigned long x){return __builtin_pext64(x,~0UL);}
      unsigned long pdep64_maskall(unsigned long x){return __builtin_pdep64(x,~0UL);}
      unsigned long pext64_masksparse(unsigned long x){return __builtin_pext64(x,0x80000000000000f5UL);}
      unsigned long pdep64_masksparse(unsigned long x){return __builtin_pdep64(x,0x80000000000000f5UL);}
      unsigned long pext64_maskdense(unsigned long x){return __builtin_pext64(x,0xf0f00ff033cc55aaUL);}
      unsigned long pdep64_maskdense(unsigned long x){return __builtin_pdep64(x,0xf0f00ff033cc55aaUL);}
      unsigned pext32_mask0(unsigned x){return __builtin_pext32(x,0U);}
      unsigned pdep32_mask0(unsigned x){return __builtin_pdep32(x,0U);}
      unsigned pext32_maskall(unsigned x){return __builtin_pext32(x,~0U);}
      unsigned pdep32_maskall(unsigned x){return __builtin_pdep32(x,~0U);}
      unsigned pext32_masksparse(unsigned x){return __builtin_pext32(x,0x800000f5U);}
      unsigned pdep32_masksparse(unsigned x){return __builtin_pdep32(x,0x800000f5U);}
      unsigned pext32_maskdense(unsigned x){return __builtin_pext32(x,0xf0f033ccU);}
      unsigned pdep32_maskdense(unsigned x){return __builtin_pdep32(x,0xf0f033ccU);}
      unsigned long pext64_constargs(void){return __builtin_pext64(0x123456789abcdef0UL,0xf0f00ff033cc55aaUL);}
      unsigned long pdep64_constargs(void){return __builtin_pdep64(0x123456789abcdef0UL,0xf0f00ff033cc55aaUL);}
      unsigned pext32_constargs(void){return __builtin_pext32(0x89abcdefU,0xf0f033ccU);}
      unsigned pdep32_constargs(void){return __builtin_pdep32(0x89abcdefU,0xf0f033ccU);}
      unsigned long pext64_zero_src(unsigned long m){return __builtin_pext64(0UL,m);}
      unsigned long pdep64_zero_src(unsigned long m){return __builtin_pdep64(0UL,m);}
      unsigned pext32_zero_src(unsigned m){return __builtin_pext32(0U,m);}
      unsigned pdep32_zero_src(unsigned m){return __builtin_pdep32(0U,m);}
      int side;
      unsigned long src_effect(void){side++;return 0x123456789abcdef0UL;}
      unsigned long ctrl_effect(void){side++;return 0x80000000000000f5UL;}
      unsigned long pext64_effects(void){return __builtin_pext64(src_effect(),ctrl_effect());}
      unsigned long pdep64_effects(void){return __builtin_pdep64(src_effect(),ctrl_effect());}
      unsigned long pext64_constmask_effect(void){return __builtin_pext64(src_effect(),0x80000000000000f5UL);}
      unsigned long pdep64_constmask_effect(void){return __builtin_pdep64(src_effect(),0x80000000000000f5UL);}
      unsigned long pext64_zero_src_effect(void){return __builtin_pext64(0UL,ctrl_effect());}
      unsigned long pdep64_zero_src_effect(void){return __builtin_pdep64(0UL,ctrl_effect());}
    "#;
    let object=compile_source(source).unwrap();
    let dir=std::env::temp_dir().join(format!("minic-pext-edge-{}-{}",
        std::process::id(),std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("native.o"),object).unwrap();
    fs::write(dir.join("oracle.c"),r#"
      #include <assert.h>
      #include <stdint.h>
      unsigned long pext64_c(unsigned long,unsigned long),pdep64_c(unsigned long,unsigned long);
      unsigned pext32_c(unsigned,unsigned),pdep32_c(unsigned,unsigned);
      unsigned long pext64_mask0(unsigned long),pdep64_mask0(unsigned long);
      unsigned long pext64_maskall(unsigned long),pdep64_maskall(unsigned long);
      unsigned long pext64_masksparse(unsigned long),pdep64_masksparse(unsigned long);
      unsigned long pext64_maskdense(unsigned long),pdep64_maskdense(unsigned long);
      unsigned pext32_mask0(unsigned),pdep32_mask0(unsigned);
      unsigned pext32_maskall(unsigned),pdep32_maskall(unsigned);
      unsigned pext32_masksparse(unsigned),pdep32_masksparse(unsigned);
      unsigned pext32_maskdense(unsigned),pdep32_maskdense(unsigned);
      unsigned long pext64_constargs(void),pdep64_constargs(void);
      unsigned pext32_constargs(void),pdep32_constargs(void);
      unsigned long pext64_zero_src(unsigned long),pdep64_zero_src(unsigned long);
      unsigned pext32_zero_src(unsigned),pdep32_zero_src(unsigned);
      extern int side;
      unsigned long pext64_effects(void),pdep64_effects(void);
      unsigned long pext64_constmask_effect(void),pdep64_constmask_effect(void);
      unsigned long pext64_zero_src_effect(void),pdep64_zero_src_effect(void);
      static uint64_t dep(uint64_t x,uint64_t m,unsigned bits){
        uint64_t r=0,b=1;
        for(unsigned i=0;i<bits;i++,m>>=1) if(m&1){if(x&b)r|=UINT64_C(1)<<i;b<<=1;}
        return bits==32?(uint32_t)r:r;
      }
      static uint64_t ext(uint64_t x,uint64_t m,unsigned bits){
        uint64_t r=0,b=1;
        for(unsigned i=0;i<bits;i++,m>>=1) if(m&1){if(x&(UINT64_C(1)<<i))r|=b;b<<=1;}
        return bits==32?(uint32_t)r:r;
      }
      int main(void){
        uint64_t xs[]={0,UINT64_MAX,UINT64_C(0x123456789abcdef0),
          UINT64_C(0x8000000000000000),UINT64_C(0xffff0000ffff0000),1};
        uint64_t m64[]={0,UINT64_MAX,1,UINT64_C(0x8000000000000000),
          UINT64_C(0x80000000000000f5),UINT64_C(0xf0f00ff033cc55aa),
          UINT64_C(0xaaaaaaaaaaaaaaaa),UINT64_C(0x5555555555555555)};
        uint32_t m32[]={0,UINT32_MAX,1,UINT32_C(0x80000000),
          UINT32_C(0x800000f5),UINT32_C(0xf0f033cc),
          UINT32_C(0xaaaaaaaa),UINT32_C(0x55555555)};
        for(unsigned i=0;i<sizeof(xs)/sizeof(xs[0]);i++){
          uint64_t x=xs[i];
          for(unsigned j=0;j<sizeof(m64)/sizeof(m64[0]);j++){
            uint64_t m=m64[j];
            assert(pext64_c(x,m)==ext(x,m,64));
            assert(pdep64_c(x,m)==dep(x,m,64));
            assert(pext64_zero_src(m)==0 && pdep64_zero_src(m)==0);
          }
          assert(pext64_mask0(x)==0 && pdep64_mask0(x)==0);
          assert(pext64_maskall(x)==x && pdep64_maskall(x)==x);
          assert(pext64_masksparse(x)==ext(x,UINT64_C(0x80000000000000f5),64));
          assert(pdep64_masksparse(x)==dep(x,UINT64_C(0x80000000000000f5),64));
          assert(pext64_maskdense(x)==ext(x,UINT64_C(0xf0f00ff033cc55aa),64));
          assert(pdep64_maskdense(x)==dep(x,UINT64_C(0xf0f00ff033cc55aa),64));
        }
        uint32_t x32=UINT32_C(0x89abcdef);
        for(unsigned j=0;j<sizeof(m32)/sizeof(m32[0]);j++){
          uint32_t m=m32[j];
          assert(pext32_c(x32,m)==(uint32_t)ext(x32,m,32));
          assert(pdep32_c(x32,m)==(uint32_t)dep(x32,m,32));
          assert(pext32_zero_src(m)==0 && pdep32_zero_src(m)==0);
        }
        assert(pext32_mask0(x32)==0 && pdep32_mask0(x32)==0);
        assert(pext32_maskall(x32)==x32 && pdep32_maskall(x32)==x32);
        assert(pext32_masksparse(x32)==(uint32_t)ext(x32,UINT32_C(0x800000f5),32));
        assert(pdep32_masksparse(x32)==(uint32_t)dep(x32,UINT32_C(0x800000f5),32));
        assert(pext32_maskdense(x32)==(uint32_t)ext(x32,UINT32_C(0xf0f033cc),32));
        assert(pdep32_maskdense(x32)==(uint32_t)dep(x32,UINT32_C(0xf0f033cc),32));
        assert(pext64_constargs()==ext(UINT64_C(0x123456789abcdef0),UINT64_C(0xf0f00ff033cc55aa),64));
        assert(pdep64_constargs()==dep(UINT64_C(0x123456789abcdef0),UINT64_C(0xf0f00ff033cc55aa),64));
        assert(pext32_constargs()==(uint32_t)ext(UINT32_C(0x89abcdef),UINT32_C(0xf0f033cc),32));
        assert(pdep32_constargs()==(uint32_t)dep(UINT32_C(0x89abcdef),UINT32_C(0xf0f033cc),32));
        for(uint32_t m=0;m<65536;m++){
          uint64_t x=UINT64_C(0x123456789abcdef0);
          assert(pext64_c(x,m)==ext(x,m,64));
          assert(pdep64_c(x,m)==dep(x,m,64));
          assert(pext32_c((uint32_t)x,m)==(uint32_t)ext((uint32_t)x,m,32));
          assert(pdep32_c((uint32_t)x,m)==(uint32_t)dep((uint32_t)x,m,32));
        }
        uint64_t sx=UINT64_C(0x123456789abcdef0), sm=UINT64_C(0x80000000000000f5);
        side=0; assert(pext64_effects()==ext(sx,sm,64)); assert(side==2);
        side=0; assert(pdep64_effects()==dep(sx,sm,64)); assert(side==2);
        side=0; assert(pext64_constmask_effect()==ext(sx,sm,64)); assert(side==1);
        side=0; assert(pdep64_constmask_effect()==dep(sx,sm,64)); assert(side==1);
        side=0; assert(pext64_zero_src_effect()==0); assert(side==1);
        side=0; assert(pdep64_zero_src_effect()==0); assert(side==1);
        return 0;
      }
    "#).unwrap();
    let mut oracle_built=false;
    for compiler in ["cc","clang"] {
        if !Command::new(compiler).arg("--version").output()
            .is_ok_and(|output|output.status.success())
        {
            continue;
        }
        oracle_built=true;
        let exe=format!("oracle-{compiler}");
        let link=Command::new(compiler).current_dir(&dir)
            .args(["-O2","oracle.c","native.o","-o",&exe]).output().unwrap();
        assert!(link.status.success(),"{compiler}: {}",
            String::from_utf8_lossy(&link.stderr));
        let run=Command::new(dir.join(&exe)).output().unwrap();
        assert!(run.status.success(),"{compiler}: {}",
            String::from_utf8_lossy(&run.stderr));
    }
    assert!(oracle_built,"neither cc nor clang is available for the C oracle");
    fs::remove_dir_all(dir).unwrap();
}
