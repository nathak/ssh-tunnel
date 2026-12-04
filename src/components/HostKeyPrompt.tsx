import type { ConnectError } from "../api";

interface Props {
  error: ConnectError;
  host: string;
  onTrust: (fingerprint: string) => void;
  onReset: () => void;
  onCancel: () => void;
}

/** 호스트 키 문제로 연결이 거부됐을 때 보여 주는 확인 창. 원격 문자열은 텍스트로만 렌더링한다. */
export function HostKeyPrompt({ error, host, onTrust, onReset, onCancel }: Props) {
  if (error.kind === "hostKeyUnknown") {
    return (
      <div className="hostkey-prompt">
        <h3>처음 접속하는 서버입니다</h3>
        <p><strong>{host}</strong>의 호스트 키 지문입니다. 서버 관리자가 알려 준 값과 같을 때만 신뢰하세요.</p>
        <code>{error.fingerprint}</code>
        <div className="hostkey-actions">
          <button className="primary" onClick={() => onTrust(error.fingerprint)}>지문을 신뢰하고 연결</button>
          <button className="secondary" onClick={onCancel}>취소</button>
        </div>
      </div>
    );
  }
  if (error.kind === "hostKeyMismatch") {
    return (
      <div className="hostkey-prompt danger">
        <h3>호스트 키가 바뀌었습니다</h3>
        <p>저장된 지문과 서버가 보낸 지문이 다릅니다. 서버를 다시 설치했거나, 중간자 공격일 수 있습니다.</p>
        <dl>
          <dt>저장된 지문</dt><dd><code>{error.expected}</code></dd>
          <dt>서버가 보낸 지문</dt><dd><code>{error.got}</code></dd>
        </dl>
        <p>서버가 바뀐 것이 확실할 때만 저장된 지문을 초기화하세요. 초기화하면 이 프로젝트의 터널도 멈춥니다.</p>
        <div className="hostkey-actions">
          <button className="danger" onClick={onReset}>저장된 지문 초기화</button>
          <button className="secondary" onClick={onCancel}>닫기</button>
        </div>
      </div>
    );
  }
  return null;
}
