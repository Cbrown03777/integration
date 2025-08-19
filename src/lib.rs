use anchor_lang::{ToAccountMetas, AccountDeserialize};
use serde::{Deserialize, Serialize};
use solana_program::hash::Hash;
use solana_program::program_pack::Pack;
use solana_program::{
    hash::hash as solana_hash,
    instruction::Instruction,
    pubkey::Pubkey,
    system_instruction,
};
use solana_program_test::*;
use solana_sdk::{
    signature::{Keypair, Signer},
    transaction::Transaction,
    transport::TransportError,
};
use spl_associated_token_account::{
    get_associated_token_address,
    instruction::create_associated_token_account,
};
use spl_token::{
    instruction as token_instruction,
    state::{Account as TokenAccount, Mint},
};
use std::time::{SystemTime, UNIX_EPOCH};

// Import nodefi_vault program
use nodefi_vault::{
    ID as VAULT_PID,
    accounts::{InitializeVault, StakeTokens, WithdrawTokens, ClaimRewards},
    state::{VaultState, UserStake},
};

// We load the compiled BPF .so rather than using an in-process adapter

// JSON RPC bridge data structure
#[derive(Serialize, Deserialize, Debug)]
pub struct RewardEvent {
    pub user: String,
    pub stake_amount: u64,
    pub reward_amount: u64,
    pub timestamp: u64,
    pub epoch: u64,
}

// Mock function for sending data to JSON RPC
async fn send_to_evm_bridge(event: RewardEvent) -> Result<(), Box<dyn std::error::Error>> {
    println!("Sending to EVM bridge: {:?}", event);
    
    println!("EVM Bridge Event: User {} claimed {} tokens on epoch {} for staking {} tokens",
    event.user, event.reward_amount, event.epoch, event.stake_amount);
    
    // Example of how you might send this in production:
    // let client = reqwest::Client::new();
    // let res = client.post("https://your-bridge-endpoint.com/rewards")
    //     .json(&event)
    //     .send()
    //     .await?;
    
    Ok(())
}

// Helper to get current timestamp
fn get_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("Time went backwards")
        .as_secs()
}

// Helper to get current epoch (for demo - in production would fetch from Solana)
fn get_current_epoch() -> u64 {
    // This is a mock. In production, you'd fetch from a Solana RPC
    123
}

#[tokio::test]
async fn test_vault_full_flow() -> Result<(), TransportError> {
    // 1. Setup program test environment
    // Ensure the BPF is built and available for program-test to load
    // Prefer the program-local build output: programs/nodefi_vault/target/deploy/nodefi_vault.so
    let so_path = std::path::PathBuf::from("../../programs/nodefi_vault/target/deploy/nodefi_vault.so");
    assert!(so_path.exists(), "nodefi_vault.so not found at {:?}. Run `anchor build` before tests.", so_path);

    // Help solana-program-test locate the compiled .so by setting out directories
    // Use the program-local target/deploy (works with WSL and custom CARGO_TARGET_DIR)
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let deploy_dir = std::path::Path::new(&manifest_dir).join("../../programs/nodefi_vault/target/deploy");
    let deploy_dir_abs = deploy_dir.canonicalize().unwrap_or(deploy_dir);
    println!("[test] Using deploy dir: {}", deploy_dir_abs.display());
    std::env::set_var("SBF_OUT_DIR", &deploy_dir_abs);
    std::env::set_var("BPF_OUT_DIR", &deploy_dir_abs);

    // Register the program by name; program-test will load nodefi_vault.so from the out dir
    let mut pt = ProgramTest::default();
    pt.add_program("nodefi_vault", VAULT_PID, None);
    
    let mut ctx = pt.start_with_context().await;
    let banks = &mut ctx.banks_client;
    let payer = &ctx.payer;
    let recent_blockhash = ctx.last_blockhash;
    
    // 2. Create additional test user
    let user = Keypair::new();
    
    // Fund user wallet
    let tx = Transaction::new_signed_with_payer(
        &[system_instruction::transfer(
            &payer.pubkey(),
            &user.pubkey(),
            2_000_000_000, // 2 SOL
        )],
        Some(&payer.pubkey()),
        &[payer],
        recent_blockhash,
    );
    banks.process_transaction(tx).await.unwrap();
    
    // 3. Create token mint and ATAs
    // SOL token (what gets staked)
    let sol_mint = create_mint(banks, payer, recent_blockhash, 9, payer.pubkey()).await;
    let user_sol_account = create_ata(banks, payer, &recent_blockhash, &sol_mint, &user.pubkey()).await;
    
    // 4. Derive PDA addresses
    let (vault_pda, _vault_bump) = Pubkey::find_program_address(&[b"vault", sol_mint.as_ref()], &VAULT_PID);
    let (vault_authority_pda, _) = Pubkey::find_program_address(&[b"vault-authority", vault_pda.as_ref()], &VAULT_PID);
    
    // stSOL token (receipt token for staking) with vault_authority as mint authority
    let stsol_mint = create_mint(banks, payer, recent_blockhash, 9, vault_authority_pda).await;
    let user_stsol_account = create_ata(banks, payer, &recent_blockhash, &stsol_mint, &user.pubkey()).await;
    
    let vault_sol_account = create_ata(banks, payer, &recent_blockhash, &sol_mint, &vault_pda).await;
    let vault_reward_account = create_ata(banks, payer, &recent_blockhash, &sol_mint, &vault_pda).await;
    
    // 5. Mint SOL tokens to user
    mint_to(banks, payer, &recent_blockhash, &sol_mint, &user_sol_account, 10_000_000_000).await?;
    
    // 6. Initialize vault
    let reward_rate = 500; // 5% in basis points
    let init_vault_ix = create_init_vault_ix(
        &vault_pda,
        &payer.pubkey(),
        &sol_mint,
        &vault_reward_account,
        reward_rate,
    );
    
    let tx = Transaction::new_signed_with_payer(
        &[init_vault_ix],
        Some(&payer.pubkey()),
        &[payer],
        recent_blockhash,
    );
    banks.process_transaction(tx).await.unwrap();
    
    // Verify vault was initialized
    let vault_account = banks.get_account(vault_pda).await.unwrap().unwrap();
    let vault_state = VaultState::try_deserialize(&mut vault_account.data.as_ref()).unwrap();
    assert_eq!(vault_state.token_mint, sol_mint);
    assert_eq!(vault_state.reward_rate, reward_rate);
    
    // 7. Stake tokens
    let stake_amount = 5_000_000_000; // 5 tokens
    let (user_stake_pda, _) = Pubkey::find_program_address(
        &[b"user-stake", user.pubkey().as_ref(), vault_pda.as_ref()],
        &VAULT_PID,
    );
    
    // Stake with vault authority signing for stSOL mint
    let stake_ix = create_stake_tokens_ix(
        &vault_pda,
        &vault_authority_pda,
        &user.pubkey(),
        &user_sol_account,
        &user_stake_pda,
        &vault_sol_account,
        &stsol_mint,
        &user_stsol_account,
        stake_amount,
    );
    
    let tx = Transaction::new_signed_with_payer(
        &[stake_ix],
        Some(&user.pubkey()),
        &[&user],
        recent_blockhash,
    );
    banks.process_transaction(tx).await.unwrap();
    
    // Verify SOL was transferred
    let vault_sol_state = get_token_account(banks, &vault_sol_account).await;
    assert_eq!(vault_sol_state.amount, stake_amount);
    
    // Verify user received stSOL tokens via stake (receipt token)
    let user_stsol_state = get_token_account(banks, &user_stsol_account).await;
    assert_eq!(user_stsol_state.amount, stake_amount);
    
    // 8. Claim rewards and send to EVM bridge
    let claim_ix = create_claim_rewards_ix(
        &vault_pda,
        &user.pubkey(),
        &user_stake_pda,
        &user_sol_account,
        &vault_reward_account,
    );
    
    let tx = Transaction::new_signed_with_payer(
        &[claim_ix],
        Some(&user.pubkey()),
        &[&user],
        recent_blockhash,
    );
    banks.process_transaction(tx).await.unwrap();
    
    // Get updated user stake account
    let user_stake_account = banks.get_account(user_stake_pda).await.unwrap().unwrap();
    let user_stake = UserStake::try_deserialize(&mut user_stake_account.data.as_ref()).unwrap();
    
    // Expected reward: stake_amount * reward_rate / 10000 = 5_000_000_000 * 500 / 10000 = 250_000_000
    let expected_reward = stake_amount * reward_rate / 10000;
    assert_eq!(user_stake.reward_debt, expected_reward);
    
    // 9. Create and send reward event to EVM bridge
    let reward_event = RewardEvent {
        user: user.pubkey().to_string(),
        stake_amount: stake_amount,
        reward_amount: expected_reward,
        timestamp: get_timestamp(),
        epoch: get_current_epoch(),
    };
    
    // Send event to EVM bridge (mocked for test)
    send_to_evm_bridge(reward_event).await.unwrap();
    
    // 10. Withdraw some tokens
    let withdraw_amount = 2_000_000_000; // 2 tokens
    
    // Now do the withdrawal (program burns receipt inside)
    let withdraw_ix = create_withdraw_tokens_ix(
        &vault_pda,
        &user.pubkey(),
        &user_stake_pda,
        &user_sol_account,
        &vault_sol_account,
        &stsol_mint,
        &user_stsol_account,
        withdraw_amount,
    );
    
    let tx = Transaction::new_signed_with_payer(
        &[withdraw_ix],
        Some(&user.pubkey()),
        &[&user],
        recent_blockhash,
    );
    banks.process_transaction(tx).await.unwrap();
    
    // Verify SOL withdrawal
    let vault_sol_state = get_token_account(banks, &vault_sol_account).await;
    assert_eq!(vault_sol_state.amount, stake_amount - withdraw_amount);
    
    // Verify stSOL balance was reduced
    let user_stsol_state = get_token_account(banks, &user_stsol_account).await;
    assert_eq!(user_stsol_state.amount, stake_amount - withdraw_amount);
    
    Ok(())
}

// Helper functions to create instructions

fn create_init_vault_ix(
    vault: &Pubkey,
    payer: &Pubkey,
    token_mint: &Pubkey,
    reward_vault: &Pubkey,
    reward_rate: u64,
) -> Instruction {
    let accounts = InitializeVault {
        vault: *vault,
        payer: *payer,
        token_mint: *token_mint,
        reward_vault: *reward_vault,
        token_program: spl_token::ID,
        system_program: solana_program::system_program::ID,
        rent: solana_program::sysvar::rent::ID,
    };
    
    let mut data = Vec::new();
    data.extend_from_slice(&solana_hash(b"global:initialize_vault").to_bytes()[..8]);
    data.extend_from_slice(&reward_rate.to_le_bytes());
    
    Instruction {
        program_id: VAULT_PID,
        accounts: accounts.to_account_metas(None),
        data,
    }
}

fn create_stake_tokens_ix(
    vault: &Pubkey,
    vault_authority: &Pubkey,
    user: &Pubkey,
    user_token_account: &Pubkey,
    user_stake: &Pubkey,
    vault_token_account: &Pubkey,
    stsol_mint: &Pubkey,
    user_stsol_account: &Pubkey,
    amount: u64,
) -> Instruction {
    let accounts = StakeTokens {
        vault: *vault,
        vault_authority: *vault_authority,
        user: *user,
        user_token_account: *user_token_account,
        user_stake: *user_stake,
        vault_token_account: *vault_token_account,
        stsol_mint: *stsol_mint,
        user_stsol_account: *user_stsol_account,
        token_program: spl_token::ID,
        system_program: solana_program::system_program::ID,
        rent: solana_program::sysvar::rent::ID,
    };
    
    let mut data = Vec::new();
    data.extend_from_slice(&solana_hash(b"global:stake_tokens").to_bytes()[..8]);
    data.extend_from_slice(&amount.to_le_bytes());
    
    Instruction {
        program_id: VAULT_PID,
        accounts: accounts.to_account_metas(None),
        data,
    }
}

fn create_withdraw_tokens_ix(
    vault: &Pubkey,
    user: &Pubkey,
    user_stake: &Pubkey,
    user_token_account: &Pubkey,
    vault_token_account: &Pubkey,
    stsol_mint: &Pubkey,
    user_stsol_account: &Pubkey,
    amount: u64,
) -> Instruction {
    let accounts = WithdrawTokens {
        vault: *vault,
        user: *user,
        user_stake: *user_stake,
        user_token_account: *user_token_account,
        vault_token_account: *vault_token_account,
        stsol_mint: *stsol_mint,
        user_stsol_account: *user_stsol_account,
        token_program: spl_token::ID,
    };
    
    let mut data = Vec::new();
    data.extend_from_slice(&solana_hash(b"global:withdraw_tokens").to_bytes()[..8]);
    data.extend_from_slice(&amount.to_le_bytes());
    
    Instruction {
        program_id: VAULT_PID,
        accounts: accounts.to_account_metas(None),
        data,
    }
}

fn create_claim_rewards_ix(
    vault: &Pubkey,
    user: &Pubkey,
    user_stake: &Pubkey,
    user_reward_token_account: &Pubkey,
    reward_vault: &Pubkey,
) -> Instruction {
    let accounts = ClaimRewards {
        vault: *vault,
        user: *user,
        user_stake: *user_stake,
        user_reward_token_account: *user_reward_token_account,
        reward_vault: *reward_vault,
        token_program: spl_token::ID,
    };
    
    let mut data = Vec::new();
    data.extend_from_slice(&solana_hash(b"global:claim_rewards").to_bytes()[..8]);
    
    Instruction {
        program_id: VAULT_PID,
        accounts: accounts.to_account_metas(None),
        data,
    }
}

// Utility functions for token handling

async fn create_mint(
    banks: &mut BanksClient,
    payer: &Keypair,
    recent_blockhash: Hash,
    decimals: u8,
    mint_authority: Pubkey,
) -> Pubkey {
    let mint = Keypair::new();
    let rent = banks.get_rent().await.unwrap();
    let rent_lamports = rent.minimum_balance(Mint::LEN);
    
    let tx = Transaction::new_signed_with_payer(
        &[
            system_instruction::create_account(
                &payer.pubkey(),
                &mint.pubkey(),
                rent_lamports,
                Mint::LEN as u64,
                &spl_token::ID,
            ),
            token_instruction::initialize_mint(
                &spl_token::ID,
                &mint.pubkey(),
                &mint_authority,
                None,
                decimals,
            ).unwrap(),
        ],
        Some(&payer.pubkey()),
        &[payer, &mint],
        recent_blockhash,
    );
    
    banks.process_transaction(tx).await.unwrap();
    mint.pubkey()
}

async fn create_ata(
    banks: &mut BanksClient,
    payer: &Keypair,
    recent_blockhash: &Hash,
    mint: &Pubkey,
    owner: &Pubkey,
) -> Pubkey {
    let ata = get_associated_token_address(owner, mint);
    
    let tx = Transaction::new_signed_with_payer(
        &[create_associated_token_account(
            &payer.pubkey(),
            owner,
            mint,
            &spl_token::ID,
        )],
        Some(&payer.pubkey()),
        &[payer],
        *recent_blockhash,
    );
    
    // It's okay if this fails with "already exists"
    let _ = banks.process_transaction(tx).await;
    ata
}

async fn mint_to(
    banks: &mut BanksClient,
    payer: &Keypair,
    recent_blockhash: &Hash,
    mint: &Pubkey,
    dst: &Pubkey,
    amount: u64,
) -> Result<(), TransportError> {
    let tx = Transaction::new_signed_with_payer(
        &[token_instruction::mint_to(
            &spl_token::ID,
            mint,
            dst,
            &payer.pubkey(),
            &[],
            amount,
        ).unwrap()],
        Some(&payer.pubkey()),
        &[payer],
        *recent_blockhash,
    );
    
    banks.process_transaction(tx).await?;
    Ok(())
}

async fn get_token_account(
    banks: &mut BanksClient,
    pubkey: &Pubkey,
) -> TokenAccount {
    let account = banks.get_account(*pubkey).await.unwrap().unwrap();
    TokenAccount::unpack_from_slice(&account.data).unwrap()
}

// Helper function to log account info
fn msg(message: &str) {
    println!("{}", message);
}