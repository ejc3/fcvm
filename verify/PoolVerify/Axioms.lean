import Lean
import PoolVerify.Spec
import PoolVerify.Proofs
import PoolVerify.Breaks
import PoolVerify.Table

/-!
# What each theorem rests on, and the table

The same sweep as the other models (`ResumeVerify/Axioms.lean` says what it checks), allowing
Lean's three axioms, `propext`, `Quot.sound` and `Classical.choice` (which core's list lemmas
use), and nothing else: no `sorry`, no added axiom, no `native_decide`. Then the check that
`table.fnv`, which the Rust test compares the real `Table` with, is this model's.
-/

open Lean Elab Command in
elab "#check_pool_axioms" : command => do
  let env ← getEnv
  let allowed : List Name := [``propext, ``Quot.sound, ``Classical.choice]
  let lib : Name := `PoolVerify
  -- every source file of the library is imported by this one
  let dir := (System.FilePath.mk (← getFileName)).parent.getD "."
  let here := env.header.mainModule
  let modules := env.header.moduleNames
  for entry in (← dir.readDir) do
    if entry.path.extension == some "lean" then
      let name := lib ++ Name.mkSimple (entry.path.fileStem.getD "")
      unless name == here || modules.contains name do
        throwError "{name} is not imported by {here}: the axiom sweep would not see it"
  -- everything declared in the library's modules
  let decls := env.constants.fold (init := #[]) fun acc name info =>
    match env.getModuleIdxFor? name with
    | some idx => if lib.isPrefixOf modules[idx.toNat]! then acc.push (name, info) else acc
    -- declared in this file, above the sweep
    | none => acc.push (name, info)
  let mut bad : Array String := #[]
  let mut theorems : Array Name := #[]
  for (name, info) in decls do
    match info with
    | .axiomInfo _ => bad := bad.push s!"{name} is an axiom"
    | .thmInfo _ | .defnInfo _ | .opaqueInfo _ =>
      if info matches .thmInfo _ then theorems := theorems.push name
      let axioms ← collectAxioms name
      let extra := axioms.toList.filter (!allowed.contains ·)
      if !extra.isEmpty then bad := bad.push s!"{name} depends on {extra}"
    | _ => pure ()
  let must : List Name := [`Pool.reachable_inv, `Pool.one_lease, `Pool.queue_agrees,
    `Pool.lent_is_clean, `Pool.at_most, `Pool.work_lt, `Pool.own_run_bounded, `Pool.own_serves,
    `Pool.settled, `Pool.progress, `Pool.breaks_noReset, `Pool.breaks_noRearm,
    `Pool.breaks_noSurplus]
  if must.any (!theorems.contains ·) then
    throwError "the axiom sweep found {theorems.size} theorems in {lib} and not the ones it must"
  if !bad.isEmpty then
    throwError "declarations resting on more than Lean's three axioms:\n{"\n".intercalate bad.toList}"

/-- info: 'Pool.settled' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms Pool.settled
/-- info: 'Pool.lent_is_clean' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms Pool.lent_is_clean

#guard Pool.Table.digest == include_str "table.fnv"

-- The sweep, last: everything above is looked at. Nothing goes below this line.
#check_pool_axioms
