#!/usr/bin/env rust-script
//! Подсказка: открывающая скобка } здесь не код.
//! Второй комментарий.
/*! Внешний
    /* вложенный [комментарий] */
    всё ещё комментарий } */
mod дом {
    fn цвет() {
        // first ordinary line
        // second ordinary line )
        let values = [
            42,
            11,
        ];
        let raw = br###"example [
            fn imaginary() { "//not code" }
            ]"###;
        if values[0] > 4 {
            drop(raw);
        }
    }
}
