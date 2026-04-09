use std::env;
use std::fs::{File, OpenOptions};
use std::io::{Write, stdin, stdout};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

struct Redirects {
    stdin_file: Option<File>,
    stdout_file: Option<File>,
}

fn parse_redirects(args: Vec<String>) -> (Vec<String>, Redirects) {
    let mut clean_args: Vec<String> = Vec::new();
    let mut redirects = Redirects {
        stdin_file: None,
        stdout_file: None,
    };

    let mut iter = args.into_iter().peekable();
    while let Some(token) = iter.next() {
        match token.as_str() {
            "<" => {
                if let Some(filename) = iter.next() {
                    match File::open(&filename) {
                        Ok(f) => redirects.stdin_file = Some(f),
                        Err(e) => eprintln!("ownshell: {}: {}", filename, e),
                    }
                } else {
                    eprintln!("ownshell: syntax error near '<'");
                }
            }
            ">" => {
                if let Some(filename) = iter.next() {
                    match File::create(&filename) {
                        Ok(f) => redirects.stdout_file = Some(f),
                        Err(e) => eprintln!("ownshell: {}: {}", filename, e),
                    }
                } else {
                    eprintln!("ownshell: syntax error near '>'");
                }
            }
            ">>" => {
                if let Some(filename) = iter.next() {
                    match OpenOptions::new().append(true).create(true).open(&filename) {
                        Ok(f) => redirects.stdout_file = Some(f),
                        Err(e) => eprintln!("ownshell: {}: {}", filename, e),
                    }
                } else {
                    eprintln!("ownshell: syntax error near '>>'");
                }
            }
            _ => clean_args.push(token),
        }
    }
    (clean_args, redirects)
}

/// glob 패턴을 실제 파일 경로 목록으로 전개하는 함수
///
/// 처리 방식:
///   - *, ?, [ 중 하나라도 포함된 토큰만 glob 전개 대상으로 판별
///   - glob::glob()으로 현재 디렉터리 기준 매칭 경로를 수집
///   - 매칭 결과가 있으면 그 목록으로 교체, 없으면 원래 토큰 유지 (bash 기본 동작)
///   - 잘못된 패턴이거나 glob 문자가 없는 토큰은 그대로 통과
///
/// 왜 별도 함수로 분리했는가:
///   각 토큰이 1개 → N개로 늘어날 수 있어 단순 map보다 flat_map 구조가 필요하고,
///   이 로직이 길어지면 main 루프 가독성을 해치기 때문에 함수로 캡슐화했습니다.
fn expand_globs(args: Vec<String>) -> Vec<String> {
    let mut expanded = Vec::new();

    for arg in args {
        // glob 특수문자가 없으면 파일시스템 조회 없이 바로 통과
        // 이유: 불필요한 glob::glob 호출을 피해 성능 유지
        if !arg.contains('*') && !arg.contains('?') && !arg.contains('[') {
            expanded.push(arg);
            continue;
        }

        match glob::glob(&arg) {
            Ok(paths) => {
                // 유효한 경로만 String으로 변환해 수집
                // entry가 Err인 경우(권한 없음 등)는 filter_map으로 조용히 건너뜀
                let matches: Vec<String> = paths
                    .filter_map(|entry| entry.ok().map(|p| p.to_string_lossy().into_owned()))
                    .collect();

                if matches.is_empty() {
                    // 매칭 파일 없음: bash 기본 동작처럼 패턴 원문을 그대로 인자로 전달
                    // (nullglob 옵션 없이 동작 — 패턴이 사라지지 않음)
                    expanded.push(arg);
                } else {
                    // 매칭된 경로 목록으로 1개 토큰을 N개로 교체
                    // glob 크레이트는 경로를 알파벳순으로 정렬해 반환함
                    expanded.extend(matches);
                }
            }
            Err(_) => {
                // glob 문법 오류(e.g. 닫히지 않은 '[')는 원문 유지
                expanded.push(arg);
            }
        }
    }

    expanded
}

fn main() {
    // ─── 시그널 핸들러 등록 ───────────────────────────────────────────────────

    // SIGINT (Ctrl+C): 일반 프로그램은 종료되지만 쉘은 현재 입력줄만 취소해야 함
    // AtomicBool 플래그로 핸들러 → 메인 루프 간 안전하게 신호를 전달
    // Arc로 핸들러 클로저와 메인 루프가 플래그를 공유
    let interrupted = Arc::new(AtomicBool::new(false));
    {
        let flag = Arc::clone(&interrupted);
        ctrlc::set_handler(move || {
            // 플래그만 세팅 (println! 등 비동기-시그널-안전하지 않은 작업은 메인 루프에서 처리)
            flag.store(true, Ordering::SeqCst);
        })
        .expect("SIGINT 핸들러 등록 실패");
    }

    // SIGTERM: kill 명령 등 외부에서 오는 종료 요청
    // signal_hook::flag::register는 AtomicBool을 직접 연결하는 가장 안전한 방식
    let terminate = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, Arc::clone(&terminate))
        .expect("SIGTERM 핸들러 등록 실패");

    // SIGTSTP (Ctrl+Z): 잡 컨트롤이 없는 쉘에서 자신이 정지(stop)되지 않도록 빈 핸들러 등록
    // exec() 이후 자식 프로세스는 SIG_DFL로 리셋되므로 자식 동작에는 영향 없음
    unsafe {
        signal_hook::low_level::register(signal_hook::consts::SIGTSTP, || {})
            .expect("SIGTSTP 핸들러 등록 실패");
    }

    // ─────────────────────────────────────────────────────────────────────────

    loop {
        // SIGTERM 수신 확인: 종료 요청이 들어온 경우 정상 종료
        if terminate.load(Ordering::SeqCst) {
            eprintln!("\nownshell: SIGTERM 수신, 종료합니다.");
            std::process::exit(0);
        }

        print!("> ");
        stdout().flush().unwrap();

        let mut input = String::new();
        // read_line은 시그널 인터럽트(EINTR) 시 Interrupted 에러를 반환할 수 있음
        let bytes_read = match stdin().read_line(&mut input) {
            Ok(n) => n,
            // SIGINT 등 시그널로 read가 중단된 경우 → 0으로 처리해 아래 분기에서 처리
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => 0,
            Err(e) => {
                eprintln!("ownshell: 입력 오류: {}", e);
                break;
            }
        };

        // SIGINT (Ctrl+C) 수신: 현재 입력줄을 취소하고 새 프롬프트를 표시
        // 터미널이 이미 ^C를 출력하고 새 줄로 이동했으므로 추가 출력 불필요
        if interrupted.load(Ordering::SeqCst) {
            interrupted.store(false, Ordering::SeqCst);
            continue;
        }

        // EOF (Ctrl+D): 입력 스트림 종료 → 쉘 정상 종료
        if bytes_read == 0 {
            println!("exit");
            break;
        }

        // must be peekable so we know when we are on the last command
        let mut commands = input.trim().split('|').peekable();
        let mut previous_command = None;

        while let Some(command) = commands.next() {
            let parsed_args = match shlex::split(command.trim()) {
                Some(args) if !args.is_empty() => args,
                None => {
                    eprintln!("Error: mismatched quotes");
                    previous_command = None;
                    continue;
                }
                _ => continue,
            };

            // 1단계: $VAR, ${VAR}, ~ 형태의 표현식을 실제 값으로 치환(Expansion)
            // shellexpand::full은 tilde(~)와 환경 변수($VAR/${VAR}) 모두 처리함
            // 정의되지 않은 변수가 있으면 원문 그대로 유지 (에러 무시)
            let parsed_args: Vec<String> = parsed_args
                .into_iter()
                .map(|arg| {
                    shellexpand::full(&arg)
                        .map(|s| s.into_owned())
                        .unwrap_or_else(|_| arg)
                })
                .collect();

            // 2단계: glob 패턴(*, ?, []) 전개
            // shellexpand 이후에 실행해야 ~/*.txt 같은 패턴이 올바르게 처리됨
            // 이유: tilde가 먼저 절대경로로 바뀌어야 glob이 파일시스템에서 정확히 탐색 가능
            let parsed_args = expand_globs(parsed_args);

            let cmd = parsed_args[0].as_str();
            let args = &parsed_args[1..];

            // VAR=value 형태의 환경 변수 직접 대입 처리 (e.g., FOO=bar, MY_PATH=/usr/bin)
            // key는 영문자·숫자·언더스코어만 허용 (bash 변수명 규칙 준수)
            // std::env::set_var로 현재 프로세스 환경에 즉시 반영되며,
            // 이후 Command::new()로 생성하는 자식 프로세스에 자동 상속됨
            if let Some((key, value)) = cmd.split_once('=') {
                if !key.is_empty() && key.chars().all(|c| c.is_alphanumeric() || c == '_') {
                    // edition 2024부터 set_var는 멀티스레드 환경에서 UB 가능성으로 unsafe
                    // 이 쉘은 단일 스레드로 동작하므로 안전하게 사용 가능
                    unsafe { env::set_var(key, value) };
                    previous_command = None;
                    continue;
                }
            }

            match cmd {
                "cd" => {
                    let new_dir = args.first().map_or("/", |x| x.as_str());
                    let root = std::path::Path::new(new_dir);
                    if let Err(e) = std::env::set_current_dir(&root) {
                        eprintln!("{}", e);
                    }

                    previous_command = None;
                }
                "exit" => {
                    std::process::exit(0);
                }
                "export" => {
                    // export KEY=VALUE : 새 환경 변수를 설정하고 자식 프로세스에 전달
                    // export KEY       : 이미 쉘에 존재하는 변수는 그대로 유지,없으면 빈 문자열로 등록
                    // std::env::set_var로 설정한 값은 현재 프로세스와
                    // 이후 생성되는 모든 자식 프로세스에 자동으로 상속됨
                    for arg in args {
                        if let Some((key, value)) = arg.split_once('=') {
                            // KEY=VALUE 형태: 환경 변수 등록
                            // edition 2024부터 set_var는 unsafe (단일 스레드이므로 안전)
                            unsafe { env::set_var(key, value) };
                        } else {
                            // KEY만 있는 형태: 이미 설정된 값은 그대로 두고,
                            // 존재하지 않을 경우 빈 문자열로 초기화
                            if env::var(arg).is_err() {
                                unsafe { env::set_var(arg, "") };
                            }
                        }
                    }
                    previous_command = None;
                }
                _ => {
                    // 1) parsed_args 전체를 파싱하여 리다이렉션 분리
                    let (clean_args, redirects) = parse_redirects(parsed_args);
                    let cmd = clean_args[0].as_str();
                    let args = &clean_args[1..];
                    // 2) stdin 결정: 파이프 > 파일 리다이렉션 > 상속 순서
                    let stdin = if let Some(file) = redirects.stdin_file {
                        std::process::Stdio::from(file)
                    } else {
                        previous_command.map_or(
                            std::process::Stdio::inherit(),
                            |output: std::process::Child| {
                                std::process::Stdio::from(output.stdout.unwrap())
                            },
                        )
                    };
                    // 3) stdout 결정: 다음 파이프 > 파일 리다이렉션 > 상속
                    let stdout = if commands.peek().is_some() {
                        std::process::Stdio::piped()
                    } else if let Some(file) = redirects.stdout_file {
                        std::process::Stdio::from(file)
                    } else {
                        std::process::Stdio::inherit()
                    };
                    let output = Command::new(cmd)
                        .args(args)
                        .stdin(stdin)
                        .stdout(stdout)
                        .spawn();
                    match output {
                        Ok(output) => {
                            previous_command = Some(output);
                        }
                        Err(e) => {
                            previous_command = None;
                            eprintln!("{}", e);
                        }
                    };
                }
            }
        }

        if let Some(mut final_command) = previous_command {
            // block until the final command has finished
            final_command.wait().unwrap();
        }
    }
}
