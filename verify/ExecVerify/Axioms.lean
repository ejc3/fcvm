import Lean
import ExecVerify.Spec
import ExecVerify.Proofs
import ExecVerify.Breaks
import ExecVerify.Epoch

/-!
# What each theorem rests on

The same sweep as the other models (`ResumeVerify/Axioms.lean` says what it checks), allowing
Lean's three axioms, `propext`, `Quot.sound` and `Classical.choice` (which some of core's tactics
and lemmas bring in), and nothing else.
-/

open Lean Elab Command in
elab "#check_exec_axioms" : command => do
  let env ← getEnv
  let allowed : List Name := [``propext, ``Quot.sound, ``Classical.choice]
  let lib : Name := `ExecVerify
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
  let must : List Name := [`Exec.reachable_inv, `Exec.nothing_without_go, `Exec.source_once,
    `Exec.at_most_once, `Exec.done_ran, `Exec.cut_is_marked, `Exec.runs_after_the_report, `Exec.resend_runs_twice,
    `Exec.unmarked_waits_forever, `Exec.unmarked_cuts, `Exec.snapshot_runs_twice,
    `Exec.queued_go_runs_twice, `Exec.quiet_refuses_that_snapshot, `Exec.onePhase_runs_twice,
    `Exec.onePhase_cannot_tell, `Exec.Epoch.read_late_hides_the_snapshot,
    `Exec.Epoch.read_first_sees_every_death]
  if must.any (!theorems.contains ·) then
    throwError "the axiom sweep found {theorems.size} theorems in {lib} and not the ones it must"
  if !bad.isEmpty then
    throwError "declarations resting on more than Lean's three axioms:\n{"\n".intercalate bad.toList}"

/-- info: 'Exec.at_most_once' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms Exec.at_most_once
/-- info: 'Exec.nothing_without_go' depends on axioms: [propext, Classical.choice, Quot.sound] -/
#guard_msgs in #print axioms Exec.nothing_without_go

-- The sweep, last: everything above is looked at. Nothing goes below this line.
#check_exec_axioms
