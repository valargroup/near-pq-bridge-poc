use crate::near_expect::NearExpect;
use near_plugins::AccessControllable;

use crate::{
    env, network::Address, psbt_wrapper::PsbtWrapper, require, Amount, Contract, Event, Role,
    ScriptBuf, TxOut, U128, VUTXO,
};

impl Contract {
    #[allow(clippy::too_many_arguments)]
    pub fn check_withdraw_psbt_valid(
        &self,
        target_btc_address: String,
        withdraw_change_address_script_pubkey: &ScriptBuf,
        withdraw_psbt: &PsbtWrapper,
        vutxos: &[VUTXO],
        amount: u128,
        withdraw_fee: u128,
        max_gas_fee: Option<U128>,
    ) -> (u128, u128) {
        let config = self.internal_config();
        let vutxos_len = u32::try_from(vutxos.len()).unwrap_or_else(|_| {
            env::panic_str("vutxos len overflow");
        });
        let utxo_num = self.data().utxos.len() + vutxos_len;
        let (input_num, change_num, actual_received_amount, gas_fee) = self.check_withdraw_psbt(
            withdraw_psbt,
            target_btc_address,
            withdraw_change_address_script_pubkey,
            vutxos,
            amount,
            withdraw_fee,
        );

        if let Some(max_gas_fee) = max_gas_fee {
            require!(
                gas_fee <= max_gas_fee.0,
                format!(
                    "Gas fee does not match the provided max fee (gas fee = {}; max gas fee = {})",
                    gas_fee, max_gas_fee.0
                )
            );
        }

        require!(
            change_num <= usize::from(config.max_change_number),
            format!("change_num must not exceed {}", config.max_change_number)
        );
        require!(
            input_num <= usize::from(config.max_withdrawal_input_number),
            format!(
                "input must not exceed {}",
                config.max_withdrawal_input_number
            )
        );

        if utxo_num < config.passive_management_lower_limit {
            require!(input_num < change_num, "require input_num < change_num");
        } else if utxo_num > config.passive_management_upper_limit {
            require!(input_num > change_num, "require input_num > change_num");
        }

        Event::WithdrawBtcDetail {
            cost_nbtc: amount.into(),
            withdraw_fee: withdraw_fee.into(),
            btc_gas_fee: gas_fee.into(),
            actual_received_amount: actual_received_amount.into(),
        }
        .emit();
        (actual_received_amount, gas_fee)
    }

    pub fn check_active_management_psbt_valid(
        &self,
        psbt: &PsbtWrapper,
        vutxos: &[VUTXO],
    ) -> (u128, u128) {
        let config = self.internal_config();

        let input_num = psbt.get_input_num();
        let output_num = psbt.get_output_num();
        if !is_merge_unhealthy_utxos(output_num, vutxos, config.unhealthy_utxo_amount) {
            require!(
                input_num <= usize::from(config.max_active_utxo_management_input_number),
                format!(
                    "require input_num <= {}",
                    config.max_active_utxo_management_input_number
                )
            );
            require!(
                output_num <= usize::from(config.max_active_utxo_management_output_number),
                format!(
                    "require output_num <= {}",
                    config.max_active_utxo_management_output_number
                )
            );
        }

        let (output_amount, gas_fee) =
            self.check_psbt_output_all_change_address(psbt, vutxos, true, false);
        (output_amount, gas_fee)
    }

    pub fn check_psbt_output_all_change_address(
        &self,
        psbt: &PsbtWrapper,
        vutxos: &[VUTXO],
        force_healthy_output: bool,
        is_cancel: bool,
    ) -> (u128, u128) {
        let config = self.internal_config();
        let withdraw_change_address_script_pubkey = config.get_change_script_pubkey();
        let input_amount = vutxos
            .iter()
            .map(|vutxo| u128::from(vutxo.get_amount()))
            .sum::<u128>();
        let output_amount = psbt
            .get_output()
            .iter()
            .map(|v| {
                if force_healthy_output {
                    require!(
                        v.value.to_sat() > config.unhealthy_utxo_amount
                            && u128::from(v.value.to_sat()) <= config.max_change_amount,
                        "The output amount is not in the valid range"
                    );
                } else {
                    require!(
                        u128::from(v.value.to_sat()) >= config.min_change_amount
                            && u128::from(v.value.to_sat()) <= config.max_change_amount,
                        "The output amount is not in the valid range"
                    );
                }
                require!(
                    v.script_pubkey == withdraw_change_address_script_pubkey,
                    "Invalid output script_pubkey"
                );
                u128::from(v.value.to_sat())
            })
            .sum::<u128>();
        let gas_fee = input_amount
            .checked_sub(output_amount)
            .near_expect("The output amount exceeds the input amount");
        Self::check_min_fee_chain_specific(psbt, gas_fee);
        if !is_cancel {
            require!(
                gas_fee >= config.min_btc_gas_fee && gas_fee <= config.max_btc_gas_fee,
                format!(
                    "Invalid gas fee ({}). valid range: [{}, {}].",
                    gas_fee, config.min_btc_gas_fee, config.max_btc_gas_fee
                )
            );
        }
        (output_amount, gas_fee)
    }

    pub fn check_withdraw_psbt(
        &self,
        psbt: &PsbtWrapper,
        target_btc_address: String,
        withdraw_change_address_script_pubkey: &ScriptBuf,
        vutxos: &[VUTXO],
        amount: u128,
        withdraw_fee: u128,
    ) -> (usize, usize, u128, u128) {
        let config = self.internal_config();
        let (min_input_amount, total_input_amount) = vutxos
            .iter()
            .map(|vutxo| u128::from(vutxo.get_amount()))
            .fold((u128::MAX, 0u128), |(min, sum), v| (min.min(v), sum + v));
        let mut total_output_amount = 0;
        let mut actual_received_amounts = vec![];
        let mut change_amounts = vec![];
        let signer_is_unrestricted =
            self.acl_has_role(Role::UnrestrictedRelayer.into(), env::signer_account_id());

        if !psbt.get_output().is_empty() {
            // `None` when the target is a shielded-only Zcash unified address (no transparent
            // receiver): the user is paid via the Orchard bundle and every transparent output
            // is change, so there is nothing for a transparent output to match against.
            let target_address_script_pubkey = self
                .internal_config()
                .target_script_pubkey(&target_btc_address);

            psbt.get_output().iter().for_each(|output| {
                let output_value = output.value.to_sat() as u128;
                total_output_amount += output_value;
                if target_address_script_pubkey.as_ref() == Some(&output.script_pubkey) {
                    actual_received_amounts.push(output_value);
                } else if &output.script_pubkey == withdraw_change_address_script_pubkey {
                    require!(
                        output_value >= config.min_change_amount,
                        "The change amount is too small"
                    );
                    require!(
                        signer_is_unrestricted || output_value < min_input_amount,
                        "The change amount must be less than the smallest input, or the caller must have the UnrestrictedRelayer role"
                    );
                    change_amounts.push(output_value);
                } else {
                    let output_address =
                        Address::from_script(&output.script_pubkey, config.chain.clone())
                            .near_expect("Unsupported btc address type");
                    env::panic_str(
                        format!("Invalid transaction output address: {}", output_address).as_str(),
                    );
                }
            });
        }

        total_output_amount += psbt.add_extra_outputs(&mut actual_received_amounts);

        require!(
            actual_received_amounts.len() == 1,
            "only one user output is allowed."
        );
        let actual_received_amount = actual_received_amounts[0];
        let input_num = psbt.get_input_num();
        let change_num = change_amounts.len();
        if input_num > change_num {
            require!(
                change_amounts
                    .into_iter()
                    .all(|v| v < config.max_change_amount),
                format!(
                    "Any change amount should be less than {} when input_num > change_num",
                    config.max_change_amount
                )
            );
        }
        let gas_fee = total_input_amount
            .checked_sub(total_output_amount)
            .near_expect("The output amount exceeds the input amount");
        let expected_received_amount = amount
            .checked_sub(withdraw_fee)
            .and_then(|amount| amount.checked_sub(gas_fee))
            .near_expect("The amount does not cover the withdraw fee and gas fee");
        require!(
            actual_received_amount == expected_received_amount,
            format!(
                "The user's output amount ({}) must be equal to {}",
                actual_received_amount, expected_received_amount
            )
        );
        require!(
            gas_fee >= config.min_btc_gas_fee && gas_fee <= config.max_btc_gas_fee,
            format!(
                "Invalid gas fee ({}). valid range: [{}, {}].",
                gas_fee, config.min_btc_gas_fee, config.max_btc_gas_fee
            )
        );

        self.check_psbt_chain_specific(psbt, gas_fee, target_btc_address);
        (input_num, change_num, actual_received_amount, gas_fee)
    }
}

impl Contract {
    pub fn generate_vutxos(&mut self, psbt: &mut PsbtWrapper) -> (Vec<String>, Vec<VUTXO>) {
        let (utxo_storage_keys, vutxos) = self.remove_vutxo_by_psbt(psbt);

        let input_utxo = vutxos
            .iter()
            .map(|v| TxOut {
                value: Amount::from_sat(v.get_amount()),
                script_pubkey: self.utxo_script_pubkey(&v.get_path()),
            })
            .collect();

        psbt.set_input_utxo(input_utxo);
        #[cfg(feature = "zcash")]
        psbt.set_pq_input_script_len(
            vutxos
                .iter()
                .filter_map(|v| crate::zcash_utils::committee::input_script_len(&v.get_path()))
                .max(),
        );

        (utxo_storage_keys, vutxos)
    }
}

pub fn is_merge_unhealthy_utxos(
    output_num: usize,
    vutxos: &[VUTXO],
    unhealthy_utxo_amount: u64,
) -> bool {
    output_num == 1
        && vutxos
            .iter()
            .all(|v| v.get_amount() <= unhealthy_utxo_amount)
}
