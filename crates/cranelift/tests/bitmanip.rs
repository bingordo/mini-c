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
