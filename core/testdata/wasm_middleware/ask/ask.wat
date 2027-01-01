;; A middleware module whose hook asks the model. It stores the JSON from
;; `simple-call-llm` as its state and returns no actions.
(component
  (import "sakanacode:middleware/host@0.1.0" (instance $host
    (export "simple-call-llm" (func (param "system-prompt" string) (param "user-message" string) (result string)))
    (export "set-state" (func (param "value-json" string)))))
  (core module $libc
    (memory (export "memory") 64)
    (global $next (mut i32) (i32.const 1024))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $p i32)
      (local.set $p (i32.and (i32.add (global.get $next) (i32.const 7)) (i32.const -8)))
      (global.set $next (i32.add (local.get $p) (local.get 3)))
      (local.get $p)))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "memory" (core memory $memory))
  (alias core export $libc "realloc" (core func $realloc))
  (core func $ask (canon lower (func $host "simple-call-llm") (memory $memory) (realloc $realloc)))
  (core func $save (canon lower (func $host "set-state") (memory $memory)))
  (core module $main
    (import "env" "memory" (memory 1))
    (import "env" "ask" (func $ask (param i32 i32 i32 i32 i32)))
    (import "env" "save" (func $save (param i32 i32)))
    (data (i32.const 16) "{\"actions\":[],\"commands\":[]}")
    (func $answer (result i32)
      (i32.store (i32.const 0) (i32.const 16))
      (i32.store (i32.const 4) (i32.const 28))
      (i32.const 0))
    (func (export "handle") (param i32 i32) (result i32)
      (call $ask (i32.const 16) (i32.const 1) (i32.const 16) (i32.const 1) (i32.const 64))
      (call $save (i32.load (i32.const 64)) (i32.load (i32.const 68)))
      (call $answer))
    (func (export "slash-commands") (param i32 i32) (result i32) (call $answer)))
  (core instance $main (instantiate $main
    (with "env" (instance
      (export "memory" (memory $memory))
      (export "ask" (func $ask))
      (export "save" (func $save))))))
  (func (export "handle") (param "event-json" string) (result string)
    (canon lift (core func $main "handle") (memory $memory) (realloc $realloc)))
  (func (export "slash-commands") (param "context-json" string) (result string)
    (canon lift (core func $main "slash-commands") (memory $memory) (realloc $realloc))))
