// An intentionally syntax-only sample; macros are not executed.
#![allow(dead_code)]
pub mod дом {
    #[derive(Debug)]
    pub struct Окно { pub ширина: u32 }
    pub enum Событие { Новый { код: u32 }, Стоп }
    pub trait Вид { fn вид(&self); }
    impl Вид for Окно { fn вид(&self) {} }
    impl Окно {
        pub const МАКС: u32 = 12;
        pub fn новое() -> Self { Self { ширина: 1 } }
        pub fn рисуй(&self) { if true { fn вложенная() {} } }
        pub async fn жди(&self) {}
    }
    pub type Размер = u32;
    pub static ВЫСОТА: u32 = 8;
    pub fn r#type() { let _ = r###"fn выдумка() {}"###; }
    macro_rules! рисунок { () => { fn скрытая() {} }; }
}
pub fn рисуй() {}
