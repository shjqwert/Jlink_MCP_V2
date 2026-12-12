use std::{fs, path::Path};

use jlink_domain::{
    ErrorCode, FirmwareIdentityPlan, FirmwareImage, FlashModifiedState, JlinkError,
    ProgramExecutionFacts, ProgramRequest, ProgramStage, TargetConnectionSpec, TargetState,
    ValidationInvalidation, VerifyMismatchAccumulator, validate_flash_range,
    validate_image_flash_ranges,
};

use crate::{gateway::DllGateway, session::TargetSessionManager};

/// Executes one already Schema-validated Flash request on the unique gateway.
///
/// HSS and active-session conflicts are rejected before file or DLL access.
/// Image parsing and all device-region checks complete before the first target
/// side effect. A successful Flash mutation invalidates session validation.
pub(crate) fn execute_program(
    session: &mut TargetSessionManager,
    gateway: &mut DllGateway,
    target: &TargetConnectionSpec,
    request: ProgramRequest,
) -> Result<(), JlinkError> {
    session.ensure_program_allowed(target)?;
    match request {
        ProgramRequest::Flash {
            image,
            base_address,
            verify,
            symbols_elf,
            after,
            loader_ram,
        } => {
            let loader_ram = loader_ram.ok_or_else(missing_loader_ram_error)?;
            let image = read_image(&image, base_address)?;
            let regions = gateway.device_flash_regions(target.device())?;
            validate_image_flash_ranges(&image, &regions)?;
            let firmware = verify
                .then(|| verified_symbol_plan(symbols_elf.as_deref(), &image))
                .flatten();
            let mut facts = prepare_mutation(session, gateway, target)?;
            if let Err(error) = gateway.program_image(&image, loader_ram, &mut facts) {
                return handle_program_failure(session, gateway, facts, error);
            }
            session.record_flash_modified();
            if verify {
                if let Err(error) = gateway.reset_halt_for_flash() {
                    return handle_program_failure(session, gateway, facts, error);
                }
                facts.last_trusted_target_state = Some(TargetState::Halted);
                facts.advance(
                    ProgramStage::VerifyPreparation,
                    ProgramStage::RangeVerification,
                );
                if let Err(error) = verify_image(gateway, &image) {
                    let state = gateway
                        .observe_target_state()
                        .unwrap_or(TargetState::Unknown);
                    facts.last_trusted_target_state = Some(state);
                    session.record_program_state(state);
                    return Err(facts.known_error(error));
                }
                facts.advance(ProgramStage::RangeVerification, ProgramStage::FinalState);
            } else {
                facts.current_stage = ProgramStage::FinalState;
            }
            let state = match gateway.apply_program_after(after) {
                Ok(state) => state,
                Err(error) => return handle_program_failure(session, gateway, facts, error),
            };
            facts.last_completed_stage = Some(ProgramStage::FinalState);
            facts.last_trusted_target_state = Some(state);
            session.record_program_state(state);
            if let Some(firmware) = firmware {
                session.record_firmware_identity(target, &firmware);
            }
            Ok(())
        }
        ProgramRequest::Erase {
            range,
            after,
            loader_ram,
        } => {
            let loader_ram = loader_ram.ok_or_else(missing_loader_ram_error)?;
            let regions = gateway.device_flash_regions(target.device())?;
            if let Some(range) = &range {
                validate_flash_range(&regions, range.address(), range.length())?;
            }
            let mut facts = prepare_mutation(session, gateway, target)?;
            let result = if let Some(range) = range {
                gateway.erase_range(range.address(), range.length(), loader_ram, &mut facts)
            } else {
                gateway.erase_chip(loader_ram, &mut facts)
            };
            if let Err(error) = result {
                return handle_program_failure(session, gateway, facts, error);
            }
            session.record_flash_modified();
            let state = match gateway.apply_program_after(after) {
                Ok(state) => state,
                Err(error) => return handle_program_failure(session, gateway, facts, error),
            };
            facts.last_completed_stage = Some(ProgramStage::FinalState);
            facts.last_trusted_target_state = Some(state);
            session.record_program_state(state);
            Ok(())
        }
        ProgramRequest::Verify {
            image,
            base_address,
            symbols_elf,
        } => {
            let image = read_image(&image, base_address)?;
            let regions = gateway.device_flash_regions(target.device())?;
            validate_image_flash_ranges(&image, &regions)?;
            verify_program_request(session, gateway, target, &image, symbols_elf.as_deref())
        }
    }
}

fn prepare_mutation(
    session: &mut TargetSessionManager,
    gateway: &mut DllGateway,
    target: &TargetConnectionSpec,
) -> Result<ProgramExecutionFacts, JlinkError> {
    let mut facts = ProgramExecutionFacts::new();
    match gateway.select_program_device(target, &mut facts) {
        Ok(true) => session.record_program_reconnect(),
        Ok(false) => {}
        Err(error) => return handle_program_failure(session, gateway, facts, error),
    }
    Ok(facts)
}

fn verify_program_request(
    session: &mut TargetSessionManager,
    gateway: &mut DllGateway,
    target: &TargetConnectionSpec,
    image: &FirmwareImage,
    symbols_elf: Option<&Path>,
) -> Result<(), JlinkError> {
    let firmware = verified_symbol_plan(symbols_elf, image);
    session.clear_firmware_identity();
    let mut facts = ProgramExecutionFacts::new();
    facts.current_stage = ProgramStage::RangeVerification;
    if let Err(error) = verify_image(gateway, image) {
        let state = gateway
            .observe_target_state()
            .unwrap_or(TargetState::Unknown);
        facts.last_trusted_target_state = Some(state);
        session.record_program_state(state);
        return Err(facts.known_error(error));
    }
    session.record_program_state(gateway.observe_target_state()?);
    if let Some(firmware) = firmware {
        session.record_firmware_identity(target, &firmware);
    }
    Ok(())
}

fn verified_symbol_plan(
    path: Option<&Path>,
    image: &FirmwareImage,
) -> Option<FirmwareIdentityPlan> {
    let elf = read_image(path?, None).ok()?;
    // The caller already validated every byte of image against the device Flash map.
    if !elf.is_covered_by(image) {
        return None;
    }
    elf.symbol_identity_plan().ok()
}

fn handle_program_failure<T>(
    session: &mut TargetSessionManager,
    gateway: &mut DllGateway,
    mut facts: ProgramExecutionFacts,
    error: JlinkError,
) -> Result<T, JlinkError> {
    if facts.last_trusted_target_state.is_none() {
        facts.last_trusted_target_state = gateway.observe_target_state().ok();
    }
    if !facts.side_effect_dispatched {
        return Err(facts.known_error(error));
    }
    gateway.close_target();
    let invalidation = match facts.flash_modified {
        FlashModifiedState::True | FlashModifiedState::Unknown => {
            ValidationInvalidation::FlashModified
        }
        FlashModifiedState::False => ValidationInvalidation::TargetConfigurationChanged,
    };
    session.record_execution_uncertain(invalidation)?;
    Err(facts.uncertain_error(&error))
}

fn missing_loader_ram_error() -> JlinkError {
    JlinkError::new(
        ErrorCode::ConfigInvalid,
        "Flash programming requires profile.loader_ram for the no-Flash preflight",
        false,
    )
    .with_detail("field", serde_json::json!("profile.loader_ram"))
}

fn read_image(path: &Path, base_address: Option<u64>) -> Result<FirmwareImage, JlinkError> {
    let bytes = fs::read(path).map_err(|error| {
        JlinkError::new(
            ErrorCode::ValueInvalid,
            format!("无法读取固件镜像 {}：{error}", path.display()),
            false,
        )
    })?;
    FirmwareImage::parse(&path.to_string_lossy(), &bytes, base_address)
}

fn verify_image(gateway: &mut DllGateway, image: &FirmwareImage) -> Result<(), JlinkError> {
    verify_readback(image, |address, length| gateway.read_bytes(address, length))
}

fn verify_readback(
    image: &FirmwareImage,
    mut read: impl FnMut(u64, usize) -> Result<Vec<u8>, JlinkError>,
) -> Result<(), JlinkError> {
    let mut mismatches = VerifyMismatchAccumulator::new();
    let mut sample = None;
    for segment in image.segments() {
        let actual = read(segment.address(), segment.data().len())?;
        mismatches.compare_segment(segment.address(), segment.data(), &actual)?;
        if sample.is_none()
            && let Some(first) = mismatches.finish()
        {
            let (address, length) = first.first_range();
            let start =
                usize::try_from(address - segment.address()).expect("offset within segment");
            let count = usize::try_from(length.min(16)).expect("bounded diagnostic sample");
            let range = start..start + count;
            sample = Some((
                address,
                &segment.data()[range.clone()],
                actual[range].to_vec(),
            ));
        }
    }
    let Some(mismatch) = mismatches.finish() else {
        return Ok(());
    };
    // One bounded Flash-only observation after the complete comparison. Never
    // repeat programming, promote a second match, or return raw target bytes.
    let (address, expected, original) = sample.expect("first mismatch was sampled");
    let mut observation = serde_json::json!({"length": expected.len()});
    let result = match read(address, expected.len()) {
        Ok(bytes) if bytes == expected => "matches_image",
        Ok(bytes) if bytes == original => "same_mismatch",
        Ok(_) => "different_readback",
        Err(error) => {
            observation["code"] = serde_json::json!(error.code);
            "read_failed"
        }
    };
    observation["result"] = serde_json::json!(result);
    Err(mismatch
        .into_error()
        .with_detail("first_mismatch_recheck", observation))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_flash_read_never_promotes_mismatch_to_success() {
        let image = FirmwareImage::parse("test.bin", &[1, 2, 3, 4, 5, 6], Some(0x236B3)).unwrap();
        for (second, expected) in [
            (vec![2, 3, 4, 5], "matches_image"),
            (vec![0; 4], "same_mismatch"),
            (vec![9; 4], "different_readback"),
        ] {
            let mut calls = vec![];
            let error = verify_readback(&image, |addr, len| {
                calls.push((addr, len));
                Ok(if calls.len() == 1 {
                    vec![1, 0, 0, 0, 0, 6]
                } else {
                    second.clone()
                })
            })
            .unwrap_err();
            assert_eq!(calls, [(0x236B3, 6), (0x236B4, 4)]);
            assert_eq!(error.code, ErrorCode::VerifyFailed);
            assert!(!error.retryable);
            let details = error.details.unwrap();
            assert_eq!(details["first_length"], 4);
            assert_eq!(details["first_mismatch_recheck"]["result"], expected);
        }
    }

    #[test]
    fn flash_diagnostic_is_bounded_and_never_hides_a_failed_read() {
        let image = FirmwareImage::parse("test.bin", &[1; 64], Some(0)).unwrap();
        let mut calls = vec![];
        let error = verify_readback(&image, |address, length| {
            calls.push((address, length));
            if calls.len() == 1 {
                Ok(vec![0; 64])
            } else {
                Err(JlinkError::new(
                    ErrorCode::TargetConnectFailed,
                    "read failed",
                    false,
                ))
            }
        })
        .unwrap_err();
        assert_eq!(calls, [(0, 64), (0, 16)]);
        assert_eq!(error.code, ErrorCode::VerifyFailed);
        let details = error.details.unwrap();
        assert_eq!(details["first_length"], 64);
        assert_eq!(
            details["first_mismatch_recheck"]["code"],
            "TARGET_CONNECT_FAILED"
        );
        let mut reads = 0;
        verify_readback(&image, |_, len| {
            reads += 1;
            Ok(vec![1; len])
        })
        .unwrap();
        assert_eq!(reads, 1);
    }

    #[test]
    fn post_action_failure_is_non_retryable_and_preserves_phase_facts() {
        let mut facts = ProgramExecutionFacts::new();
        facts.side_effect_dispatched = true;
        facts.flash_modified = FlashModifiedState::True;
        facts.last_completed_stage = Some(ProgramStage::RangeVerification);
        facts.current_stage = ProgramStage::FinalState;
        let cause = JlinkError::new(
            ErrorCode::TargetConnectFailed,
            "post-action ICSR read failed",
            true,
        );
        let error = facts.uncertain_error(&cause);

        assert_eq!(error.code, ErrorCode::ExecutionUncertain);
        assert!(!error.retryable);
        let details = error.details.expect("phase details");
        assert_eq!(
            details["last_completed_stage"],
            serde_json::json!("range_verification")
        );
        assert_eq!(details["current_stage"], serde_json::json!("final_state"));
        assert_eq!(details["flash_modified"], serde_json::json!(true));
        assert_eq!(
            details["cause_code"],
            serde_json::json!("TARGET_CONNECT_FAILED")
        );
    }
}
