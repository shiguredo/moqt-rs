//! peer harness を実 QUIC 接続で駆動する統合テスト
//!
//! pipeline の private 関数 (`receive_catalog` / `resubscribe_tracks` / `run`) を
//! クレート内から直接呼ぶ。peer 役は `tokio_moq::peer_harness` の `TestPeer` が
//! sans-I/O の `Session` と、tobi-quic の実サーバーで
//! 駆動する (モック / スタブは使わない)。
//! 待ち合わせはすべて `tokio::time::timeout` とイベント待ちで上限を設け、`sleep` で
//! タイミングを合わせない。
//!
//! run を駆動する async テストはそれぞれ独立した multi_thread runtime を作る。テストが
//! 並列に走ると、runtime ごとの既定 worker 数 (CPU 数) が積み上がって CPU が過剰に分割
//! され、QUIC の受信が数秒遅延することがあった。そのため
//! これらのテストは `worker_threads` を 2 に抑える (同期テスト `#[test]` には runtime が
//! 無いため関係しない)。

use super::*;

use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use crate::locmaf::test_support::{
    SAMPLE_DURATION, TIMESCALE, build_init_and_multi_sample_chunks, opus_sample_entry,
    rewrite_chunk_moof, rewrite_moov, vp8_sample_entry,
};
use shiguredo_moqt::loc::PROP_CODEC_STRING;
use shiguredo_moqt::message::Subscribe;
use shiguredo_moqt::message::{PublishDone, PublishSkipped, ReasonPhrase};
use shiguredo_moqt::message_parameter::{AuthorizationToken, PARAM_SUBSCRIBE_TRACKS_ID};
use shiguredo_moqt::stream::encoder::{FetchObjectInput, FetchStreamEncoder};
use shiguredo_moqt::track_properties::{TrackProperties, TrackProperty, TrackPropertyValue};
use tokio_moq::Transport;
use tokio_moq::moqt_client::MoqtClient;
use tokio_moq::peer_harness::{RequestStreamRead, TestPeer, TestPeerServer};
use tokio_moq::transport::StreamAcceptor;

/// 統合テスト全体の上限時間 (ハングを失敗として観測する)
///
/// 内側の待ち合わせ (イベント待ち 8 秒を最大 3 回、shutdown と join は 10 秒ずつ) の
/// 合計より十分に大きくし、ハング時は内側の待ち合わせで意図した assert に落ちるように
/// する。
const HARNESS_TEST_TIMEOUT: Duration = Duration::from_secs(60);

/// イベント・フレーム・ログを待つ上限時間
const EVENT_WAIT_TIMEOUT: Duration = Duration::from_secs(8);

/// shutdown と run タスクの join を待つ上限時間
const FINISH_TIMEOUT: Duration = Duration::from_secs(10);

/// テスト本体を上限時間で実行する
async fn run_with_timeout(future: impl std::future::Future<Output = ()>) {
    tokio::time::timeout(HARNESS_TEST_TIMEOUT, future)
        .await
        .expect("統合テストが上限時間以内に完了すること");
}

/// テスト用の Track Namespace (draft-ietf-moq-transport-23 §8.8 表現で `moq-example`)
fn test_track_namespace() -> TrackNamespace {
    TrackNamespace::new(vec![b"moq-example".to_vec()]).expect("テスト用の namespace を作れること")
}

/// SUBSCRIBE の RENDEZVOUS_TIMEOUT (0x04) の値を読む
///
/// library は 0x04 を解釈せずアクセサを持たないため、生のパラメータ列から varint を
/// 取り出す。値が別のエンコーディングで届いた場合はテストの前提が壊れているため panic する。
fn rendezvous_timeout_of(parameters: &MessageParameters) -> Option<u64> {
    parameters
        .as_slice()
        .iter()
        .find(|parameter| parameter.param_type == PARAM_RENDEZVOUS_TIMEOUT)
        .map(|parameter| match parameter.value {
            MessageParameterValue::VarInt(value) => value,
            ref value => {
                panic!("RENDEZVOUS_TIMEOUT は varint で届くこと: {value:?}")
            }
        })
}

/// テスト用サーバーのアドレスを MOQT URL にする
fn moqt_url_for(addr: SocketAddr) -> ServerUrl {
    parse_url(&format!("moqt://{addr}/")).expect("テスト用の URL をパースできること")
}

/// テスト用サーバーのアドレスに catalog 変数の fragment を付けた MOQT URL
fn moqt_url_with_fragment(addr: SocketAddr, fragment: &str) -> ServerUrl {
    parse_url(&format!("moqt://{addr}/#{fragment}")).expect("fragment 付き URL をパースできること")
}

/// GOAWAY の New Session URI にする (実サーバーのアドレスを指す)
fn new_session_uri(addr: SocketAddr) -> Vec<u8> {
    format!("moqt://{addr}/").into_bytes()
}

/// catalog 変数の fragment を付けた GOAWAY の New Session URI
fn new_session_uri_with_fragment(addr: SocketAddr, fragment: &str) -> Vec<u8> {
    format!("moqt://{addr}/#{fragment}").into_bytes()
}

/// 音声トラックだけを持つ独立した MSF カタログの JSON
///
/// 必須フィールド (`version` / `tracks` / `name` / `packaging` / `isLive`) と、
/// moq-sub が音声トラックを選ぶために必要な `codec` / `samplerate` /
/// `channelConfig` だけを持つ最小のカタログである。
fn audio_catalog_json() -> Vec<u8> {
    br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1"}]}"#.to_vec()
}

/// authInfo.cat を持つ音声トラックだけの独立した MSF カタログの JSON
fn audio_catalog_json_with_auth_info() -> Vec<u8> {
    br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1","authInfo":{"cat":"%cat%"}}]}"#.to_vec()
}

/// 映像トラックだけを持つ独立した MSF カタログの JSON
///
/// `width` / `height` は映像の解像度であり、テストが送る VP8 キーフレームの
/// 解像度に合わせる。
fn video_catalog_json(width: u64, height: u64) -> Vec<u8> {
    format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"video","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":{width},"height":{height},"framerate":30}}]}}"#
    )
    .into_bytes()
}

/// 映像と音声を持つ独立した MSF カタログの JSON
///
/// `width` / `height` は映像の解像度であり、テストが送る VP8 キーフレームの
/// 解像度に合わせる。
fn video_and_audio_catalog_json(width: u64, height: u64) -> Vec<u8> {
    format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"video","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":{width},"height":{height},"framerate":30}},{{"name":"audio","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1"}}]}}"#
    )
    .into_bytes()
}

/// authInfo.cat を持つ映像 track と authInfo が無い音声 track の MSF カタログの JSON
fn video_and_audio_catalog_json_with_auth_info() -> Vec<u8> {
    br#"{"version":"draft-02","tracks":[{"name":"video","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":640,"height":480,"framerate":30,"authInfo":{"cat":"%cat%"}},{"name":"audio","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1"}]}"#.to_vec()
}

/// authInfo が利用不可の映像 track と音声 track、SAP timeline の MSF カタログの JSON
fn catalog_with_unusable_auth_info_for_subscribe_tracks_json() -> Vec<u8> {
    br#"{"version":"draft-02","tracks":[{"name":"video-bad","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":640,"height":480,"framerate":30,"authInfo":{"privacy-pass":{"x":1}}},{"name":"audio","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1"},{"name":"sap-timeline","packaging":"eventtimeline","isLive":true,"eventType":"org.ietf.moq.cmsf.sap","depends":["video-bad"]}]}"#.to_vec()
}

/// video / audio が catalog と別の namespace を宣言する独立した MSF カタログの JSON
fn video_and_audio_catalog_json_with_track_namespace(track_namespace: &str) -> Vec<u8> {
    format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"video","namespace":"{track_namespace}","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":640,"height":480,"framerate":30}},{{"name":"audio","namespace":"{track_namespace}","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1"}}]}}"#
    )
    .into_bytes()
}

/// 映像と SAP Type timeline を持つ独立した MSF カタログの JSON
///
/// SAP Type timeline は `packaging` を `eventtimeline`、`eventType` を
/// `org.ietf.moq.cmsf.sap`、`depends` に対象の映像 track 名 1 要素を持つ
/// (draft-ietf-moq-cmsf-02 §3.8.2 (SAP Type timeline catalog requirements))。
fn video_and_sap_timeline_catalog_json(width: u64, height: u64) -> Vec<u8> {
    format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"video","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":{width},"height":{height},"framerate":30}},{{"name":"sap-timeline","packaging":"eventtimeline","isLive":true,"eventType":"org.ietf.moq.cmsf.sap","depends":["video"]}}]}}"#
    )
    .into_bytes()
}

/// 同じ Group の delta カタログの JSON (track を 1 つ追加する)
///
/// delta update は version を持ってはならない (draft-ietf-moq-msf-02 §5.3)。
fn catalog_delta_json(track_name: &str) -> Vec<u8> {
    format!(
        r#"{{"generatedAt":1,"deltaUpdate":[{{"op":"add","tracks":[{{"name":"{track_name}","packaging":"loc","isLive":true}}]}}]}}"#
    )
    .into_bytes()
}

/// 変数参照を含む音声カタログの JSON
///
/// `label` と `authInfo.cat` に fragment の変数を置く。moq-sub が catalog を decode する
/// 前に変数置換を適用することを確認するために使う。
fn variable_audio_catalog_json() -> Vec<u8> {
    br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1","label":"%label%","authInfo":{"cat":"%cat%"}}]}"#.to_vec()
}

/// track 名を fragment の変数にする音声カタログの JSON
///
/// 変数置換の結果が購読する track 名になるため、起動時の catalog では peer が受理した
/// SUBSCRIBE の track 名から、移行先の catalog では適用ログの track 名から確認できる。
fn variable_track_name_catalog_json() -> Vec<u8> {
    variable_track_name_catalog_json_with("track")
}

/// 指定した変数を track 名に使う音声カタログの JSON
fn variable_track_name_catalog_json_with(variable: &str) -> Vec<u8> {
    format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"%{variable}%","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1","label":"%label%"}}]}}"#
    )
    .into_bytes()
}

/// authInfo.cat を持つ、track 名を fragment の変数にする音声カタログの JSON
fn variable_track_name_catalog_json_with_auth_info() -> Vec<u8> {
    br#"{"version":"draft-02","tracks":[{"name":"%track%","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1","label":"%label%","authInfo":{"cat":"%cat%"}}]}"#.to_vec()
}

/// MSF_COMPRESSION=Gzip の Track Property
fn gzip_track_properties() -> TrackProperties {
    track_properties_with_compression(MsfCompression::Gzip.value())
}

/// 未サポートの MSF_COMPRESSION を持つ Track Property
fn unsupported_track_properties() -> TrackProperties {
    track_properties_with_compression(2)
}

/// 指定した MSF_COMPRESSION 値の Track Property
fn track_properties_with_compression(value: u64) -> TrackProperties {
    let mut properties = TrackProperties::new();
    properties.push(TrackProperty {
        prop_type: shiguredo_moqt::track_properties::PROP_MSF_COMPRESSION,
        value: TrackPropertyValue::VarInt(value),
    });
    properties
}

/// gzip 圧縮した変数参照付きの音声カタログ
fn gzip_variable_track_name_catalog_json() -> Vec<u8> {
    gzip_catalog_json(&variable_track_name_catalog_json())
}

/// gzip 圧縮した authInfo.cat 付きの変数参照音声カタログ
fn gzip_variable_track_name_catalog_json_with_auth_info() -> Vec<u8> {
    gzip_catalog_json(&variable_track_name_catalog_json_with_auth_info())
}

/// 音声カタログの JSON を gzip 圧縮する
fn gzip_catalog_json(json: &[u8]) -> Vec<u8> {
    let document = shiguredo_moqt::msf::MsfCatalogDocument::decode(json, MsfCompression::None)
        .expect("テスト用の catalog を decode できること");
    document
        .encode(MsfCompression::Gzip)
        .expect("テスト用の catalog を gzip 圧縮できること")
}

/// 変数参照を含む delta カタログの JSON
///
/// delta update は version を持ってはならない (draft-ietf-moq-msf-02 §5.3)。
fn variable_catalog_delta_json() -> Vec<u8> {
    br#"{"generatedAt":1,"deltaUpdate":[{"op":"add","tracks":[{"name":"slides","packaging":"loc","isLive":true,"label":"%delta-label%"}]}]}"#.to_vec()
}

/// パラメータに載る認可トークンを出現順に返す
fn authorization_tokens(parameters: &MessageParameters) -> Vec<AuthorizationToken> {
    parameters
        .authorization_tokens()
        .into_iter()
        .cloned()
        .collect()
}

/// 変数置換後の catalog の track と authInfo が fragment の値になっていることを確認する
fn assert_variable_catalog_applied(catalog: &MsfCatalog) {
    let audio = catalog
        .tracks
        .iter()
        .find(|track| track.name == "audio")
        .expect("audio track があること");
    assert_eq!(
        audio.label.as_deref(),
        Some("hello"),
        "track の label に fragment の値が入ること"
    );
    assert_eq!(
        audio.auth_info.as_ref().expect("authInfo があること")[0]
            .value_raw
            .as_slice(),
        b"\"token\"".as_slice(),
        "authInfo.cat に fragment の値が入ること"
    );
    let slides = catalog
        .tracks
        .iter()
        .find(|track| track.name == "slides")
        .expect("delta で追加された slides track があること");
    assert_eq!(
        slides.label.as_deref(),
        Some("world"),
        "delta update の label にも fragment の値が入ること"
    );
}

/// テスト用サーバーを立て、client を接続して SETUP 交換まで終える
///
/// client の接続と peer の受理は並行に進める (どちらも相手の SETUP を待つため、
/// 直列に await すると停止する)。
async fn connect_pair() -> (TestPeer, MoqtClient, StreamAcceptor) {
    connect_pair_with_early_uni_streams(Vec::new()).await
}

/// テスト用サーバーを立て、制御ストリーム前に指定したデータストリームを送ってから
/// client を接続し、SETUP 交換まで終える
///
/// `early_streams` の各要素を 1 本の単方向ストリームとして、peer の制御ストリームを
/// 開く前に送る。制御ストリームより前のデータストリームが SETUP 後にデータプレーンへ
/// 渡ることを確認するテストが使う。
async fn connect_pair_with_early_uni_streams(
    early_streams: Vec<Vec<u8>>,
) -> (TestPeer, MoqtClient, StreamAcceptor) {
    let mut server = TestPeerServer::start()
        .await
        .expect("テスト用サーバーを起動できること");
    let url = moqt_url_for(server.local_addr());
    let task_monitor = tokio_metrics::TaskMonitor::new();
    let params = tokio_moq::ConnectParams {
        url: &url,
        transport: Transport::Quic,
        cert: None,
        // テスト peer は自己署名証明書を使うため、証明書検証をスキップする
        insecure: true,
        impl_name: "moq-sub-test",
        max_filter_ranges: None,
        receive_datagrams: true,
        datagram_max_size: None,
        multipath: tokio_moq::multipath::MultipathOptions::default(),
        happy_eyeballs: happy_eyeballs::Config::default(),
    };
    let (connected, peer) = tokio::join!(tokio_moq::connect(&params, &task_monitor), async {
        let mut peer = server
            .accept()
            .await
            .expect("client の接続を受理できること");
        for bytes in early_streams {
            let mut send = peer
                .open_uni_send_stream()
                .await
                .expect("制御ストリーム前の単方向ストリームを開けること");
            send.send(Bytes::from(bytes))
                .await
                .expect("制御ストリーム前の単方向ストリームを送れること");
            send.finish()
                .await
                .expect("制御ストリーム前の単方向ストリームを終端できること");
        }
        peer.establish().await.expect("SETUP を交換できること");
        peer
    },);
    let (client, acceptor) = connected.expect("client を確立できること");
    (peer, client, acceptor)
}

/// 制御ストリーム前に到着したデータストリームを `moq-sub` のデータプレーンで扱える
///
/// SETUP 後に保持ストリームを `accept_recv_stream` から取得し、既存の
/// `stream_reader::peek_stream_type` と `DataPlaneHandle::recv_data_stream_type` に
/// 通す。型 varint の再読出しと、FETCH_HEADER / SUBGROUP ヘッダの復号が成立する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_uni_streams_before_control_are_registered_in_data_plane() {
    use shiguredo_moqt::stream::fetch::FetchHeader;
    use shiguredo_moqt::stream::subgroup::{SubgroupHeader, SubgroupIdMode};

    run_with_timeout(async {
        let fetch_bytes = FetchHeader { request_id: 1 }.encode();
        let subgroup_bytes = SubgroupHeader {
            track_alias: 7,
            group_id: 1,
            subgroup_id: SubgroupIdMode::Zero,
            publisher_priority: None,
            has_properties: false,
            end_of_group: false,
            first_object: false,
        }
        .encode();
        let (_peer, client, mut acceptor) =
            connect_pair_with_early_uni_streams(vec![fetch_bytes, subgroup_bytes]).await;
        let data_plane = client.data_plane();

        let (_fetch_id, mut fetch_stream, mut fetch_buf) =
            accept_data_stream(&mut acceptor, &data_plane).await;
        drain_stream_into(&mut fetch_stream, &mut fetch_buf).await;
        let (fetch_header, _) =
            FetchHeader::decode(&fetch_buf).expect("FETCH_HEADER を復号できること");
        assert_eq!(
            fetch_header.request_id, 1,
            "FETCH_HEADER の Request ID が保持されること"
        );

        let (_subgroup_id, mut subgroup_stream, mut subgroup_buf) =
            accept_data_stream(&mut acceptor, &data_plane).await;
        drain_stream_into(&mut subgroup_stream, &mut subgroup_buf).await;
        let (subgroup_header, _) =
            SubgroupHeader::decode(&subgroup_buf).expect("SUBGROUP_HEADER を復号できること");
        assert_eq!(
            subgroup_header.track_alias, 7,
            "SUBGROUP_HEADER の Track Alias が保持されること"
        );
    })
    .await;
}

/// 登録済みの受信ストリームから残りのデータを読み、バッファへ追加する
async fn drain_stream_into(stream: &mut transport::RecvStream, buf: &mut Vec<u8>) {
    loop {
        match stream
            .receive_chunk()
            .await
            .expect("受信ストリームを読めること")
        {
            transport::RecvChunk::Data(data) => buf.extend_from_slice(&data),
            transport::RecvChunk::End(_) => return,
        }
    }
}

/// client の SUBSCRIBE を peer が受理し、SUBSCRIBE_OK を返す
///
/// client は SUBSCRIBE_OK を受けるまで解決しないため、購読と受理を並行に進める。
async fn subscribe_with_peer(
    client: &mut MoqtClient,
    peer: &mut TestPeer,
    target: &SubscribeTarget,
    parameters: MessageParameters,
    alias: u64,
    ok_parameters: MessageParameters,
) -> SubscribeResult {
    let (subscribed, ()) = tokio::join!(
        client.subscribe_track_with_parameters(
            target.namespace.clone(),
            target.track_name.clone(),
            parameters,
        ),
        async {
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE の request stream を受理できること");
            let ControlMessage::Subscribe(subscribe) = message else {
                panic!("SUBSCRIBE が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_subscribe_ok(
                subscribe.request_id,
                alias,
                ok_parameters,
                TrackProperties::new(),
            )
            .await
            .expect("SUBSCRIBE_OK を送れること");
        },
    );
    subscribed.expect("SUBSCRIBE を確立できること")
}

/// catalog track の購読を FILL_PARAMETERS 付きで確立する
async fn subscribe_catalog_with_peer(
    client: &mut MoqtClient,
    peer: &mut TestPeer,
    alias: u64,
) -> SubscribeResult {
    subscribe_with_peer(
        client,
        peer,
        &SubscribeTarget {
            namespace: test_track_namespace(),
            track_name: MSF_CATALOG_TRACK_NAME.to_vec(),
            auth_tokens: SubscribeAuthTokens::UrlTokens,
        },
        catalog_subscribe_parameters(CATALOG_SUBSCRIBER_PRIORITY),
        alias,
        MessageParameters::new(),
    )
    .await
}

/// peer が client の SUBSCRIBE を受理し、SUBSCRIBE_OK を返す
async fn accept_subscription(
    peer: &mut TestPeer,
    alias: u64,
    ok_parameters: MessageParameters,
) -> Subscribe {
    accept_subscription_with_track_properties(peer, alias, ok_parameters, TrackProperties::new())
        .await
}

/// peer が client の SUBSCRIBE を受理し、Track Property 付きの SUBSCRIBE_OK を返す
async fn accept_subscription_with_track_properties(
    peer: &mut TestPeer,
    alias: u64,
    ok_parameters: MessageParameters,
    track_properties: TrackProperties,
) -> Subscribe {
    let message = peer
        .recv_request_start()
        .await
        .expect("SUBSCRIBE の request stream を受理できること");
    let ControlMessage::Subscribe(subscribe) = message else {
        panic!("SUBSCRIBE が request stream の先頭に届くこと: {message:?}");
    };
    peer.send_subscribe_ok(subscribe.request_id, alias, ok_parameters, track_properties)
        .await
        .expect("SUBSCRIBE_OK を送れること");
    subscribe
}

/// peer が client の SUBSCRIBE_TRACKS を受理し、SUBSCRIBE_TRACKS_OK を返す
///
/// 返り値は SUBSCRIBE_TRACKS の Request ID であり、PUBLISH の
/// SUBSCRIBE_TRACKS_ID パラメータに載せる。
async fn accept_subscribe_tracks(peer: &mut TestPeer) -> u64 {
    let message = peer
        .recv_request_start()
        .await
        .expect("SUBSCRIBE_TRACKS を受理できること");
    let ControlMessage::SubscribeTracks(tracks) = message else {
        panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
    };
    peer.send_request_ok(tracks.request_id)
        .await
        .expect("SUBSCRIBE_TRACKS_OK を返せること");
    tracks.request_id
}

/// SUBSCRIBE_TRACKS の結果として送る PUBLISH のメッセージパラメータを作る
fn subscribe_tracks_publish_parameters(tracks_request_id: u64) -> MessageParameters {
    let mut parameters = MessageParameters::new();
    parameters.push(MessageParameter {
        param_type: PARAM_SUBSCRIBE_TRACKS_ID,
        value: MessageParameterValue::VarInt(tracks_request_id),
    });
    parameters
}

/// SUBSCRIBE_TRACKS の結果として PUBLISH を 1 つ送る
///
/// 返り値は PUBLISH の Request ID である。PUBLISH_OK を待つかどうかは呼び出し側が決める。
async fn send_subscribe_tracks_publish(
    peer: &mut TestPeer,
    track_name: &[u8],
    alias: u64,
    tracks_request_id: u64,
    track_properties: TrackProperties,
) -> u64 {
    let request_id = peer
        .next_request_id()
        .expect("PUBLISH の Request ID を採番できること");
    peer.send_request_start(ControlMessage::Publish(Publish {
        request_id,
        track_namespace: test_track_namespace(),
        track_name: track_name.to_vec(),
        track_alias: alias,
        parameters: subscribe_tracks_publish_parameters(tracks_request_id),
        track_properties,
    }))
    .await
    .expect("PUBLISH を送れること");
    request_id
}

/// peer が開いた request stream に PUBLISH_DONE (TRACK_ENDED) を書く
///
/// `TestPeer` の Session は `send_request_start` で raw に送った PUBLISH を購読として
/// 登録しないため、Session の API ではなく開いた request stream に直接書く。
/// `stream_count` はテストのログ待ち合わせで他テストと取り違えない値を使う。
async fn send_publish_done_on_opened_request(
    peer: &mut TestPeer,
    request_id: u64,
    stream_count: u64,
) {
    peer.send_opened_request_message(
        request_id,
        ControlMessage::PublishDone(PublishDone {
            status_code: PUBLISH_DONE_TRACK_ENDED,
            stream_count,
            reason: ReasonPhrase::new("").expect("空の reason を作れること"),
        }),
    )
    .await
    .expect("PUBLISH_DONE を送れること");
}

/// 指定した Track Property 1 つだけを持つ Track Properties を作る
fn track_properties_with_bytes(prop_type: u64, bytes: Vec<u8>) -> TrackProperties {
    let mut properties = TrackProperties::new();
    properties.push(TrackProperty {
        prop_type,
        value: TrackPropertyValue::Bytes(bytes),
    });
    properties
}

/// client が受理した data stream を読み始められる状態にする
///
/// stream type を読み、`DataPlaneHandle::recv_data_stream_type` で Session へ登録する。
/// 登録しないと FETCH_HEADER / SUBGROUP_HEADER の受理が Session で拒否される。
async fn accept_data_stream(
    acceptor: &mut StreamAcceptor,
    data_plane: &DataPlaneHandle,
) -> (DataStreamId, transport::RecvStream, Vec<u8>) {
    let mut stream = acceptor
        .accept_recv_stream()
        .await
        .expect("data stream の受理が失敗しないこと")
        .expect("data stream が届くこと");
    let mut buf = Vec::new();
    let (stream_type_id, _) = match stream_reader::peek_stream_type(&mut stream, &mut buf)
        .await
        .expect("stream type を読めること")
    {
        StreamRead::Value(value) => value,
        StreamRead::Closed(end) => panic!("stream type の前に終端しないこと: {end:?}"),
    };
    let stream_id = DataStreamId(stream.stream_id());
    data_plane
        .recv_data_stream_type(stream_id, stream_type_id)
        .expect("stream type を Session へ登録できること");
    (stream_id, stream, buf)
}

/// fill fetch stream としてカタログ Object を書き、FIN で閉じる
///
/// fill fetch stream の FETCH_HEADER は起因 SUBSCRIBE の Request ID を運ぶ
/// (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))。
async fn send_catalog_fill_fetch_stream(
    peer: &mut TestPeer,
    request_id: u64,
    objects: &[(Location, Vec<u8>)],
) {
    let mut stream = peer
        .open_uni_send_stream()
        .await
        .expect("fill fetch stream を開けること");
    let mut encoder = FetchStreamEncoder::new(request_id);
    let mut buf = encoder.encode_header();
    for (location, payload) in objects {
        encoder
            .encode_object(
                &FetchObjectInput {
                    group_id: location.group_id,
                    subgroup_id: 0,
                    object_id: location.object_id,
                    publisher_priority: 128,
                    has_properties: false,
                    is_datagram_origin: false,
                    payload_length: payload.len() as u64,
                },
                None,
                &mut buf,
            )
            .expect("fill の Object を encode できること");
        buf.extend_from_slice(payload);
    }
    stream
        .send(Bytes::from(buf))
        .await
        .expect("fill fetch stream を送れること");
    stream
        .finish()
        .await
        .expect("fill fetch stream を FIN できること");
}

/// メディア FETCH 応答 stream として映像 Object を 1 つ書き、FIN で閉じる
///
/// `request_id` は自側が受理した FETCH の Request ID である。Properties は
/// FetchStreamEncoder の契約に従い Properties Length を含む形で渡す
/// (draft-ietf-moq-transport-23 §11.4.2 (Fetch Object)).
async fn send_video_fetch_stream(
    peer: &mut TestPeer,
    request_id: u64,
    location: Location,
    timestamp: u64,
    packet: &[u8],
) {
    let mut stream = peer
        .open_uni_send_stream()
        .await
        .expect("映像の FETCH 応答 stream を開けること");
    let mut encoder = FetchStreamEncoder::new(request_id);
    let mut buf = encoder.encode_header();
    // LocProperties::encode は Properties Length varint を含むため、そのまま渡す
    // (FetchStreamEncoder::encode_object の properties_data と同じ契約)
    let properties = video_loc_properties(timestamp, 90_000)
        .encode()
        .expect("映像の LOC プロパティを encode できること");
    encoder
        .encode_object(
            &FetchObjectInput {
                group_id: location.group_id,
                subgroup_id: 0,
                object_id: location.object_id,
                publisher_priority: 128,
                has_properties: true,
                is_datagram_origin: false,
                payload_length: packet.len() as u64,
            },
            Some(&properties),
            &mut buf,
        )
        .expect("FETCH 応答の映像 Object を encode できること");
    buf.extend_from_slice(packet);
    stream
        .send(Bytes::from(buf))
        .await
        .expect("映像の FETCH 応答 stream を送れること");
    stream
        .finish()
        .await
        .expect("映像の FETCH 応答 stream を FIN できること");
}

/// FETCH_HEADER だけを書いて FIN する fill fetch stream
///
/// request ID の不一致を `read_catalog_fetch_stream` に検出させるために使う。
async fn send_fill_fetch_header_only(peer: &mut TestPeer, request_id: u64) {
    let mut stream = peer
        .open_uni_send_stream()
        .await
        .expect("fill fetch stream を開けること");
    let header = FetchStreamEncoder::new(request_id).encode_header();
    stream
        .send(Bytes::from(header))
        .await
        .expect("FETCH_HEADER を送れること");
    stream
        .finish()
        .await
        .expect("fill fetch stream を FIN できること");
}

/// stream type だけを書いてすぐ RESET_STREAM する fill fetch stream
///
/// RESET_STREAM は draft-ietf-moq-transport-23 §12.5 (Stream Reset Error Codes) の
/// CANCELLED を使う。RESET_STREAM は未配送のデータを破棄しうるため (RFC 9000 §3.2)、
/// client からは stream type の前の終端として観測されうる。`receive_catalog` がこの
/// stream を警告なしで読み捨てて次の stream を待つことの確認に使う。
async fn reset_fill_fetch_stream_after_type(peer: &mut TestPeer) {
    let mut stream = peer
        .open_uni_send_stream()
        .await
        .expect("fill fetch stream を開けること");
    let mut buf = Vec::new();
    shiguredo_moqt::varint::encode(shiguredo_moqt::stream::FETCH_HEADER_TYPE, &mut buf);
    stream
        .send(Bytes::from(buf))
        .await
        .expect("stream type を送れること");
    stream
        .reset(STREAM_CANCELLED, None)
        .await
        .expect("fill fetch stream を RESET_STREAM できること");
}

/// subgroup stream としてカタログ Object を書き、FIN で閉じる
///
/// 1 本の subgroup stream は同一 Group の Object だけを持つため、Object ID は昇順に
/// 並べて渡す。Properties は持たない (カタログ Object は payload の JSON だけでよい)。
async fn send_catalog_subgroup_stream(
    peer: &mut TestPeer,
    track_alias: u64,
    objects: &[(Location, Vec<u8>)],
) {
    let first = objects
        .first()
        .expect("カタログ Object が 1 件以上あること");
    let header = SubgroupHeader {
        track_alias,
        group_id: first.0.group_id,
        subgroup_id: SubgroupIdMode::Zero,
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: true,
    };
    let mut buf = header.encode();
    let mut previous_object_id: Option<u64> = None;
    for (location, payload) in objects {
        assert_eq!(
            location.group_id, header.group_id,
            "1 本の subgroup stream の Object は同じ Group であること"
        );
        let object_id_delta = match previous_object_id {
            None => location.object_id,
            Some(previous) => location
                .object_id
                .saturating_sub(previous.saturating_add(1)),
        };
        let object = SubgroupObject {
            object_id_delta,
            payload_length: payload.len() as u64,
            status: None,
        };
        object
            .encode(false, None, &mut buf)
            .expect("subgroup の Object を encode できること");
        buf.extend_from_slice(payload);
        previous_object_id = Some(location.object_id);
    }
    let mut stream = peer
        .open_uni_send_stream()
        .await
        .expect("subgroup stream を開けること");
    stream
        .send(Bytes::from(buf))
        .await
        .expect("subgroup stream を送れること");
    stream
        .finish()
        .await
        .expect("subgroup stream を FIN できること");
}

/// SAP Type timeline Object を 1 本の subgroup stream にまとめて送る
///
/// timeline Object は Properties を持たない Object の列であるため、catalog と同じ
/// subgroup stream の形式で送る。呼び出し側は同じ Group の Object を Object ID 順に並べる。
async fn send_sap_timeline_subgroup_stream(
    peer: &mut TestPeer,
    track_alias: u64,
    objects: &[(Location, Vec<u8>)],
) {
    send_catalog_subgroup_stream(peer, track_alias, objects).await;
}

/// 音声 Object 1 つを subgroup stream で送る
///
/// 音声は 1 Object = 1 Group = 1 Subgroup stream で届く (draft-ietf-moq-loc-05 §4.1)。
/// LOC Properties は TIMESTAMP と TIMESCALE だけを持ち、
/// Properties Length varint を含む形で Object に載せる
/// (draft-ietf-moq-transport-23 §11.1.2 (Object Properties))。
async fn send_audio_subgroup_stream(
    peer: &mut TestPeer,
    track_alias: u64,
    group_id: u64,
    object_id: u64,
    timestamp: u64,
    packet: &[u8],
) {
    let mut stream = send_audio_subgroup_stream_keep_open(
        peer,
        track_alias,
        group_id,
        object_id,
        timestamp,
        packet,
    )
    .await;
    stream
        .finish()
        .await
        .expect("音声の subgroup stream を FIN できること");
}

/// 音声 Object 1 つを subgroup stream で送り、終端せずに送信ハンドルを返す
///
/// 旧 PUBLISH の購読を drain 待ちのまま保つテストが、Object を配送したあとに
/// stream を終端せず保持するために使う。
async fn send_audio_subgroup_stream_keep_open(
    peer: &mut TestPeer,
    track_alias: u64,
    group_id: u64,
    object_id: u64,
    timestamp: u64,
    packet: &[u8],
) -> transport::SendStream {
    let header = SubgroupHeader {
        track_alias,
        group_id,
        subgroup_id: SubgroupIdMode::Zero,
        publisher_priority: Some(128),
        has_properties: true,
        end_of_group: true,
        first_object: true,
    };
    let properties = audio_loc_properties(timestamp, 48_000, None)
        .encode()
        .expect("音声の LOC プロパティを encode できること");
    let object = SubgroupObject {
        object_id_delta: object_id,
        payload_length: packet.len() as u64,
        status: None,
    };
    let mut buf = header.encode();
    object
        .encode(true, Some(&properties), &mut buf)
        .expect("音声の Subgroup Object を encode できること");
    buf.extend_from_slice(packet);
    let mut stream = peer
        .open_uni_send_stream()
        .await
        .expect("音声の subgroup stream を開けること");
    stream
        .send(Bytes::from(buf))
        .await
        .expect("音声の subgroup stream を送れること");
    stream
}

/// 映像 Object 1 つを 1 本の subgroup stream で送る
///
/// object モード (draft-ietf-moq-msf-02 §4.1.1) の publisher を模し、1 Object だけを
/// 載せた Subgroup を開く。Subgroup ID は `FirstObjectId` (最初の Object ID で解決)
/// にする。LOC Properties は TIMESTAMP と TIMESCALE、キーフレームの
/// VIDEO_FRAME_MARKING を持つ。
async fn send_video_object_subgroup_stream(
    peer: &mut TestPeer,
    track_alias: u64,
    group_id: u64,
    object_id: u64,
    timestamp: u64,
    is_keyframe: bool,
    packet: &[u8],
) {
    let header = SubgroupHeader {
        track_alias,
        group_id,
        subgroup_id: SubgroupIdMode::FirstObjectId,
        publisher_priority: Some(128),
        has_properties: true,
        end_of_group: false,
        first_object: true,
    };
    // 時刻の基準をそろえるため、映像の Timescale は 90 kHz にする。
    // VIDEO_FRAME_MARKING の I ビット (0x20) でキーフレームを告知する
    let mut properties = LocProperties::new();
    properties.push(shiguredo_moqt::loc::LocProperty {
        prop_id: PROP_TIMESTAMP,
        value: LocPropertyValue::VarInt(timestamp),
    });
    properties.push(shiguredo_moqt::loc::LocProperty {
        prop_id: PROP_TIMESCALE,
        value: LocPropertyValue::VarInt(90_000),
    });
    properties.push(shiguredo_moqt::loc::LocProperty {
        prop_id: PROP_VIDEO_FRAME_MARKING,
        value: LocPropertyValue::Bytes(vec![if is_keyframe { 0xE0 } else { 0x00 }]),
    });
    let properties = properties
        .encode()
        .expect("映像の LOC プロパティを encode できること");
    let object = SubgroupObject {
        object_id_delta: object_id,
        payload_length: packet.len() as u64,
        status: None,
    };
    let mut buf = header.encode();
    object
        .encode(true, Some(&properties), &mut buf)
        .expect("映像の Subgroup Object を encode できること");
    buf.extend_from_slice(packet);
    let mut stream = peer
        .open_uni_send_stream()
        .await
        .expect("映像の subgroup stream を開けること");
    stream
        .send(Bytes::from(buf))
        .await
        .expect("映像の subgroup stream を送れること");
    stream
        .finish()
        .await
        .expect("映像の subgroup stream を FIN できること");
}

/// CMAF Object 1 つを 1 本の subgroup stream で送る
///
/// cmaf packaging の Object は moof + mdat そのものであり、Properties を持たない。
/// `object_mode` が真なら Subgroup ID を Object ID にした独立した Subgroup で送る。
async fn send_cmaf_object_subgroup_stream(
    peer: &mut TestPeer,
    track_alias: u64,
    group_id: u64,
    object_id: u64,
    payload: &[u8],
    object_mode: bool,
) {
    let mut stream = send_cmaf_object_subgroup_stream_keep_open(
        peer,
        track_alias,
        group_id,
        object_id,
        payload,
        object_mode,
    )
    .await;
    stream
        .finish()
        .await
        .expect("cmaf の subgroup stream を FIN できること");
}

/// CMAF Object 1 つを subgroup stream で送り、終端せずに送信ハンドルを返す
///
/// 旧 PUBLISH の購読を drain 待ちのまま保つテストが、Object を配送したあとに
/// stream を終端せず保持するために使う。
async fn send_cmaf_object_subgroup_stream_keep_open(
    peer: &mut TestPeer,
    track_alias: u64,
    group_id: u64,
    object_id: u64,
    payload: &[u8],
    object_mode: bool,
) -> transport::SendStream {
    let header = SubgroupHeader {
        track_alias,
        group_id,
        subgroup_id: if object_mode {
            SubgroupIdMode::FirstObjectId
        } else {
            SubgroupIdMode::Zero
        },
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: true,
    };
    let object = SubgroupObject {
        object_id_delta: object_id,
        payload_length: payload.len() as u64,
        status: None,
    };
    let mut buf = header.encode();
    object
        .encode(false, None, &mut buf)
        .expect("cmaf の Subgroup Object を encode できること");
    buf.extend_from_slice(payload);
    let mut stream = peer
        .open_uni_send_stream()
        .await
        .expect("cmaf の subgroup stream を開けること");
    stream
        .send(Bytes::from(buf))
        .await
        .expect("cmaf の subgroup stream を送れること");
    stream
}

/// 音声 Object を 1 本の subgroup stream にまとめて送る
///
/// 1 本の subgroup stream は同一 Group の Object だけを持ち、呼び出し側が並べた順に
/// 届く。重複 Object の再送のように、到着順が検証結果を左右する場面で使う。
/// 各要素は `(object_id, timestamp, payload)` で、timestamp の Timescale は 48 kHz。
async fn send_audio_subgroup_objects(
    peer: &mut TestPeer,
    track_alias: u64,
    group_id: u64,
    objects: &[(u64, u64, Vec<u8>)],
) {
    let header = SubgroupHeader {
        track_alias,
        group_id,
        subgroup_id: SubgroupIdMode::Zero,
        publisher_priority: Some(128),
        has_properties: true,
        end_of_group: true,
        first_object: true,
    };
    let mut buf = header.encode();
    let mut previous_object_id: Option<u64> = None;
    for (object_id, timestamp, packet) in objects {
        let properties = audio_loc_properties(*timestamp, 48_000, None)
            .encode()
            .expect("音声の LOC プロパティを encode できること");
        let object_id_delta = match previous_object_id {
            None => *object_id,
            Some(previous) => object_id.saturating_sub(previous.saturating_add(1)),
        };
        let object = SubgroupObject {
            object_id_delta,
            payload_length: packet.len() as u64,
            status: None,
        };
        object
            .encode(true, Some(&properties), &mut buf)
            .expect("音声の Subgroup Object を encode できること");
        buf.extend_from_slice(packet);
        previous_object_id = Some(*object_id);
    }
    let mut stream = peer
        .open_uni_send_stream()
        .await
        .expect("音声の subgroup stream を開けること");
    stream
        .send(Bytes::from(buf))
        .await
        .expect("音声の subgroup stream を送れること");
    stream
        .finish()
        .await
        .expect("音声の subgroup stream を FIN できること");
}

/// テストから run のログを待つための tracing layer
///
/// run は非同期タスクとして動くため、thread-local の subscriber では
/// イベントを取りこぼす。テストプロセスで 1 度だけグローバルに設定し、待ちたい
/// テストだけが [`subscribe_run_logs`] で受信する。
///
/// run のログ文言は本番のログ契約としてテストが内部状態の同期に使う。並列実行する
/// 他のテストのログで受信バッファが溢れないよう、pipeline の INFO 以上だけを通す。
struct RunLogLayer {
    /// 受信したログメッセージの配信
    tx: tokio::sync::broadcast::Sender<String>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RunLogLayer {
    fn enabled(
        &self,
        metadata: &tracing::Metadata<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        metadata.target().starts_with("moq_sub::pipeline")
            && matches!(
                *metadata.level(),
                tracing::Level::ERROR | tracing::Level::WARN | tracing::Level::INFO
            )
    }

    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        #[derive(Default)]
        struct MessageVisitor {
            message: String,
        }

        impl tracing::field::Visit for MessageVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.message = format!("{value:?}");
                }
            }

            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                if field.name() == "message" {
                    self.message = value.to_string();
                }
            }
        }

        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let _ = self.tx.send(visitor.message);
    }
}

/// run のログ購読を作る
///
/// テストプロセスで 1 度だけ購読を設定する。全テストのログが流れるため、
/// 待つ側は目的のメッセージだけを選ぶ。
fn subscribe_run_logs() -> tokio::sync::broadcast::Receiver<String> {
    use std::sync::OnceLock;

    use tracing_subscriber::layer::SubscriberExt;

    static LOG_BUS: OnceLock<tokio::sync::broadcast::Sender<String>> = OnceLock::new();
    let tx = LOG_BUS.get_or_init(|| {
        // 並列テストの INFO ログを十分に保持できる容量にする
        let (tx, _) = tokio::sync::broadcast::channel(16_384);
        let subscriber = tracing_subscriber::registry().with(RunLogLayer { tx: tx.clone() });
        tracing::subscriber::set_global_default(subscriber)
            .expect("テスト用の tracing subscriber を設定できること");
        tx
    });
    tx.subscribe()
}

/// 指定した文字列を含むログが届くまで待つ (上限付き)
///
/// run の内部状態が進んだことをログで観測するための同期に使う。ログメッセージは
/// run の内部状態の契約として固定する。
async fn wait_for_log(receiver: &mut tokio::sync::broadcast::Receiver<String>, needle: &str) {
    // 失敗したときに、待っていた間に流れたログから原因を追えるようにする。
    // needle に一致したログは返す必要がないため保持しない
    let mut received: Vec<String> = Vec::new();
    let wait = tokio::time::timeout(EVENT_WAIT_TIMEOUT, async {
        loop {
            match receiver.recv().await {
                Ok(message) if message.contains(needle) => return,
                Ok(message) => received.push(message),
                // 容量超過で取りこぼした場合は、次のメッセージを待つ。pipeline の
                // INFO 以上に絞り、容量を十分に取っているため通常は起きない
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("ログ購読が閉じないこと")
                }
            }
        }
    })
    .await;
    assert!(
        wait.is_ok(),
        "上限時間内にログ {needle:?} が届くこと; 受信したログ: {received:#?}"
    );
}

/// テスト用の VP8 キーフレームを 1 フレームエンコードする
///
/// run の映像受信経路 (Subgroup stream → 復号 → frame_tx) を通すため、本物の
/// libvpx エンコーダで単色でない I420 をキーフレームとしてエンコードする
/// (モック / スタブは使わない)。
fn encode_vp8_keyframe(width: usize, height: usize) -> Vec<u8> {
    use std::num::NonZeroUsize;

    use shiguredo_libvpx::{
        CodecConfig, EncodeOptions, Encoder, EncoderConfig, ImageData, ImageFormat, Vp8Config,
    };

    let mut config = EncoderConfig::new(
        width,
        height,
        ImageFormat::I420,
        CodecConfig::Vp8(Vp8Config::default()),
    );
    config.keyframe_interval = NonZeroUsize::new(1);
    config.lag_in_frames = NonZeroUsize::new(1);
    let mut encoder = Encoder::new(config).expect("テスト用の VP8 エンコーダを生成できること");
    let mut y = vec![0u8; width * height];
    for row in 0..height {
        for col in 0..width {
            y[row * width + col] = ((row + col) % 200) as u8;
        }
    }
    let u = vec![96u8; width / 2 * (height / 2)];
    let v = vec![160u8; width / 2 * (height / 2)];
    let image = ImageData::I420 {
        y: &y,
        u: &u,
        v: &v,
    };
    encoder
        .encode(
            &image,
            &EncodeOptions {
                force_keyframe: true,
            },
        )
        .expect("VP8 のキーフレームをエンコードできること");
    encoder
        .next_frame()
        .expect("エンコード結果が得られること")
        .data()
        .to_vec()
}

/// 映像 Object の LOC Properties を組み立てる
///
/// TIMESTAMP / TIMESCALE に加えて VIDEO_FRAME_MARKING の I ビットを立て、
/// キーフレームであることを publisher が告知する。Video Frame Marking は
/// draft-ietf-moq-loc-05 §2.3.2.2 (Video Frame Marking) が定め、RFC 9626
/// §3.2 (Short Extension for Non-Scalable Streams) の 1 octet 形式
/// `|S|E|I|D|0 0 0 0|` を使う (I ビットは 0x20)。
/// Object Properties への載せ方は draft-ietf-moq-transport-23 §11.1.2。
fn video_loc_properties(timestamp: u64, timescale: u64) -> LocProperties {
    let mut props = LocProperties::new();
    props.push(shiguredo_moqt::loc::LocProperty {
        prop_id: PROP_TIMESTAMP,
        value: LocPropertyValue::VarInt(timestamp),
    });
    props.push(shiguredo_moqt::loc::LocProperty {
        prop_id: PROP_TIMESCALE,
        value: LocPropertyValue::VarInt(timescale),
    });
    // 1 octet の |S|E|I|D|0 0 0 0| で、I ビット (0x20) が独立フレーム (キーフレーム)
    props.push(shiguredo_moqt::loc::LocProperty {
        prop_id: PROP_VIDEO_FRAME_MARKING,
        value: LocPropertyValue::Bytes(vec![0xE0]),
    });
    props
}

/// 映像 Object 1 つを subgroup stream で送る
///
/// 映像は 1 Group = 1 Subgroup stream で届く (draft-ietf-moq-loc-05 §4.2)。
async fn send_video_subgroup_stream(
    peer: &mut TestPeer,
    track_alias: u64,
    group_id: u64,
    object_id: u64,
    timestamp: u64,
    packet: &[u8],
) {
    let header = SubgroupHeader {
        track_alias,
        group_id,
        subgroup_id: SubgroupIdMode::Zero,
        publisher_priority: Some(128),
        has_properties: true,
        end_of_group: true,
        first_object: true,
    };
    let properties = video_loc_properties(timestamp, 90_000)
        .encode()
        .expect("映像の LOC プロパティを encode できること");
    let object = SubgroupObject {
        object_id_delta: object_id,
        payload_length: packet.len() as u64,
        status: None,
    };
    let mut buf = header.encode();
    object
        .encode(true, Some(&properties), &mut buf)
        .expect("映像の Subgroup Object を encode できること");
    buf.extend_from_slice(packet);
    let mut stream = peer
        .open_uni_send_stream()
        .await
        .expect("映像の subgroup stream を開けること");
    stream
        .send(Bytes::from(buf))
        .await
        .expect("映像の subgroup stream を送れること");
    stream
        .finish()
        .await
        .expect("映像の subgroup stream を FIN できること");
}

/// 映像の Subgroup ヘッダだけを送り、終端せずに送信ハンドルを返す
///
/// 旧 PUBLISH の購読に開いたままの受信 stream を持たせ、PUBLISH_DONE 後も drain が
/// 完了しない状態を保つテストが使う。
async fn send_video_subgroup_header_keep_open(
    peer: &mut TestPeer,
    track_alias: u64,
    group_id: u64,
) -> transport::SendStream {
    let header = SubgroupHeader {
        track_alias,
        group_id,
        subgroup_id: SubgroupIdMode::Zero,
        publisher_priority: Some(128),
        has_properties: false,
        end_of_group: false,
        first_object: true,
    };
    let mut stream = peer
        .open_uni_send_stream()
        .await
        .expect("映像の subgroup stream を開けること");
    stream
        .send(Bytes::from(header.encode()))
        .await
        .expect("映像の Subgroup ヘッダを送れること");
    stream
}

/// 音声の再生を行うテスト用 Config (映像の購読も有効にした設定)
///
/// 映像の購読を無効にすると catalog の映像 track を無視する挙動まで変わるため、
/// テストの catalog が音声だけでも `video_enabled` は有効のままにする。
///
/// テスト用 peer は自己署名証明書を使うため、システムルートストアでは検証できない。
/// `insecure` を true にして証明書検証をスキップする。
fn test_audio_config(addr: SocketAddr) -> Config {
    Config {
        url: moqt_url_for(addr),
        transport: Transport::Quic,
        cert: None,
        insecure: true,
        multipath: tokio_moq::multipath::MultipathOptions::default(),
        namespace: test_track_namespace(),
        video_enabled: true,
        audio_enabled: true,
        audio_output_device: crate::cli::AudioOutputDevice::None,
        audio_min_delay_ms: 50,
        mp4: None,
        clear_keys: Vec::new(),
        no_play: false,
        subscribe_tracks: false,
        rendezvous_timeout_ms: 10_000,
    }
}

/// デコード済み音声フレームの受信器 (blocking な std チャネルを非同期テストから待つ)
///
/// `std::sync::mpsc::Receiver` は `Sync` ではないため、`spawn_blocking` での待機と
/// 残りの取り出しを同じ受信器で行うにはロックが要る。チャネルを分けると
/// 「run が送ったフレーム」と「テストが待つフレーム」が別経路になり、待ち合わせの
/// 意味が変わってしまう。ロックは `recv_timeout` / `try_recv` の間だけ保持する。
type SharedAudioReceiver = std::sync::Arc<Mutex<std::sync::mpsc::Receiver<DecodedAudioFrame>>>;

/// デコード済み映像フレームの受信器 (blocking な std チャネルを非同期テストから待つ)
///
/// 音声と同じ理由でロックを使う。ロックは `recv_timeout` / `try_recv` の間だけ保持する。
type SharedVideoReceiver = std::sync::Arc<Mutex<std::sync::mpsc::Receiver<DecodedVideoFrame>>>;

/// run を drive するテスト用の束
struct RunningPipeline {
    /// run のタスク
    handle: tokio::task::JoinHandle<Result<()>>,
    /// graceful shutdown の制御
    shutdown: tokio_utils::ShutdownController,
    /// デコード済み音声フレームの受信器
    audio_rx: SharedAudioReceiver,
    /// デコード済み映像フレームの受信器
    frame_rx: SharedVideoReceiver,
    /// 再生側の終了通知の送信側
    ///
    /// この sender を drop すると run の `player_stop` が成立して pipeline が
    /// 終了するため、テストが終わるまで保持する。
    _player_stop: tokio::sync::oneshot::Sender<()>,
}

impl RunningPipeline {
    /// テスト用サーバーのアドレスへ接続する run を起動する
    fn start(addr: SocketAddr) -> Self {
        Self::start_with_config(test_audio_config(addr))
    }

    /// 指定した設定で run を起動する
    ///
    /// `--subscribe-tracks` や RENDEZVOUS_TIMEOUT のように、CLI のフラグで変わる
    /// 設定をテストから有効にするために使う。
    fn start_with_config(config: Config) -> Self {
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let (audio_tx, audio_rx) = test_audio_channel();
        let (player_stop_tx, player_stop_rx) = tokio::sync::oneshot::channel();
        let shutdown = tokio_utils::ShutdownController::new();
        let shutdown_monitor = shutdown.subscribe();
        let task_monitor = tokio_metrics::TaskMonitor::new();
        let handle = tokio::spawn(async move {
            run(
                config,
                PipelineIo {
                    frame_tx,
                    audio_tx,
                    display_backlog: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
                    target_latency_ms: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(-1)),
                    video_subscribed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                    player_stop: player_stop_rx,
                },
                task_monitor,
                shutdown_monitor,
            )
            .await
        });
        Self {
            handle,
            shutdown,
            audio_rx: std::sync::Arc::new(Mutex::new(audio_rx)),
            frame_rx: std::sync::Arc::new(Mutex::new(frame_rx)),
            _player_stop: player_stop_tx,
        }
    }

    /// デコード済み音声フレームを 1 つ待つ (上限付き)
    async fn next_audio(&self) -> DecodedAudioFrame {
        let audio_rx = std::sync::Arc::clone(&self.audio_rx);
        tokio::task::spawn_blocking(move || {
            audio_rx
                .lock()
                .expect("音声フレームの受信器ロックが poison されていないこと")
                .recv_timeout(EVENT_WAIT_TIMEOUT)
                .expect("上限時間内にデコード済み音声フレームが届くこと")
        })
        .await
        .expect("音声フレーム待ちの blocking タスクが panic しないこと")
    }

    /// デコード済み映像フレームを 1 つ待つ (上限付き)
    async fn next_video(&self) -> DecodedVideoFrame {
        let frame_rx = std::sync::Arc::clone(&self.frame_rx);
        tokio::task::spawn_blocking(move || {
            frame_rx
                .lock()
                .expect("映像フレームの受信器ロックが poison されていないこと")
                .recv_timeout(EVENT_WAIT_TIMEOUT)
                .expect("上限時間内にデコード済み映像フレームが届くこと")
        })
        .await
        .expect("映像フレーム待ちの blocking タスクが panic しないこと")
    }

    /// shutdown を要求し、run の終了を待つ
    async fn finish(self) -> Result<()> {
        tokio::time::timeout(FINISH_TIMEOUT, self.shutdown.shutdown())
            .await
            .expect("上限時間内に graceful shutdown が完了すること");
        tokio::time::timeout(FINISH_TIMEOUT, self.handle)
            .await
            .expect("上限時間内に run が終了すること")
            .expect("run のタスクが panic しないこと")
    }
}

/// 残っている音声フレームをすべて取り出す
///
/// run の終了後は audio チャネルの送信側が drop されるため、これ以上フレームが
/// 届かないことを `try_recv` で確定できる。
fn drain_audio(audio_rx: &SharedAudioReceiver) -> Vec<DecodedAudioFrame> {
    let audio_rx = audio_rx
        .lock()
        .expect("音声フレームの受信器ロックが poison されていないこと");
    let mut frames = Vec::new();
    while let Ok(frame) = audio_rx.try_recv() {
        frames.push(frame);
    }
    frames
}

/// 録画した MP4 ファイルから sample の track 種別を読み出す
fn recorded_track_kinds(path: &std::path::Path) -> Vec<shiguredo_mp4::TrackKind> {
    let bytes = std::fs::read(path).expect("録画した MP4 を読めること");
    let mut demuxer = shiguredo_mp4::demux::Mp4FileDemuxer::new();
    while let Some(required) = demuxer.required_input() {
        let position = required.position as usize;
        demuxer.handle_input(shiguredo_mp4::demux::Input {
            position: required.position,
            data: &bytes[position..],
        });
    }
    let mut kinds = Vec::new();
    while let Some(sample) = demuxer.next_sample().expect("MP4 の sample を読めること") {
        kinds.push(sample.track.kind);
    }
    kinds
}

/// `receive_catalog` が fill fetch stream の独立カタログと delta を適用すること
///
/// fill fetch stream は購読より前に publish された独立カタログを運び
/// (draft-ietf-moq-transport-23 §3.4 (Fill Semantics))、同じ Group の Object ID 1
/// 以降は MSF の delta update である (draft-ietf-moq-msf-02 §5 (Catalog))。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receive_catalog_applies_the_fill_fetch_catalog_and_delta() {
    run_with_timeout(async {
        let (mut peer, mut client, mut acceptor) = connect_pair().await;
        let subscribed = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
        let data_plane = client.data_plane();
        send_catalog_fill_fetch_stream(
            &mut peer,
            subscribed.request_id,
            &[
                (
                    Location {
                        group_id: 100,
                        object_id: 0,
                    },
                    audio_catalog_json(),
                ),
                (
                    Location {
                        group_id: 100,
                        object_id: 1,
                    },
                    catalog_delta_json("slides"),
                ),
            ],
        )
        .await;

        let resolution = tokio::time::timeout(
            CATALOG_TIMEOUT + Duration::from_secs(2),
            receive_catalog(
                &mut acceptor,
                &data_plane,
                subscribed.request_id,
                subscribed.track_alias,
                test_track_namespace(),
                None,
                &[],
                "",
            ),
        )
        .await
        .expect("上限時間内に catalog を解決すること")
        .expect("fill fetch stream から catalog を取得できること");
        let catalog = resolution
            .state
            .catalog()
            .expect("catalog が適用されていること");
        assert_eq!(
            track_names(catalog),
            "audio, slides",
            "独立カタログと delta の両方を適用すること"
        );
    })
    .await;
}

/// `receive_catalog` が購読 (subgroup stream) の独立カタログと delta を適用すること
///
/// fill fetch stream が届かない場合 (publisher が fill に未対応など) は、購読で
/// 再 publish される独立カタログと delta だけで解決する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receive_catalog_applies_the_subgroup_catalog_and_delta() {
    run_with_timeout(async {
        let (mut peer, mut client, mut acceptor) = connect_pair().await;
        let subscribed = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
        let data_plane = client.data_plane();
        send_catalog_subgroup_stream(
            &mut peer,
            subscribed.track_alias,
            &[
                (
                    Location {
                        group_id: 100,
                        object_id: 0,
                    },
                    audio_catalog_json(),
                ),
                (
                    Location {
                        group_id: 100,
                        object_id: 1,
                    },
                    catalog_delta_json("slides"),
                ),
            ],
        )
        .await;

        let resolution = tokio::time::timeout(
            CATALOG_TIMEOUT + Duration::from_secs(2),
            receive_catalog(
                &mut acceptor,
                &data_plane,
                subscribed.request_id,
                subscribed.track_alias,
                test_track_namespace(),
                None,
                &[],
                "",
            ),
        )
        .await
        .expect("上限時間内に catalog を解決すること")
        .expect("subgroup stream から catalog を取得できること");
        let catalog = resolution
            .state
            .catalog()
            .expect("catalog が適用されていること");
        assert_eq!(
            track_names(catalog),
            "audio, slides",
            "購読の独立カタログと delta の両方を適用すること"
        );
    })
    .await;
}

mod catalog_receive_variable_substitution_tests {
    use super::*;

    /// fill fetch stream の catalog と delta に URL fragment の変数置換を適用すること
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn receive_catalog_resolves_variables_in_fill_fetch_catalog_and_delta() {
        run_with_timeout(async {
            let (mut peer, mut client, mut acceptor) = connect_pair().await;
            let subscribed = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
            let data_plane = client.data_plane();
            send_catalog_fill_fetch_stream(
                &mut peer,
                subscribed.request_id,
                &[
                    (
                        Location {
                            group_id: 100,
                            object_id: 0,
                        },
                        variable_audio_catalog_json(),
                    ),
                    (
                        Location {
                            group_id: 100,
                            object_id: 1,
                        },
                        variable_catalog_delta_json(),
                    ),
                ],
            )
            .await;

            let fragment = "msf:moq-example--catalog&cat=token&label=hello&delta-label=world";
            let resolution = tokio::time::timeout(
                CATALOG_TIMEOUT + Duration::from_secs(2),
                receive_catalog(
                    &mut acceptor,
                    &data_plane,
                    subscribed.request_id,
                    subscribed.track_alias,
                    test_track_namespace(),
                    None,
                    &[],
                    fragment,
                ),
            )
            .await
            .expect("上限時間内に catalog を解決すること")
            .expect("fill fetch stream から catalog を取得できること");
            let catalog = resolution
                .state
                .catalog()
                .expect("catalog が適用されていること");
            assert_variable_catalog_applied(catalog);
        })
        .await;
    }

    /// Subgroup stream の catalog と delta に URL fragment の変数置換を適用すること
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn receive_catalog_resolves_variables_in_subgroup_catalog_and_delta() {
        run_with_timeout(async {
            let (mut peer, mut client, mut acceptor) = connect_pair().await;
            let subscribed = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
            let data_plane = client.data_plane();
            send_catalog_subgroup_stream(
                &mut peer,
                subscribed.track_alias,
                &[
                    (
                        Location {
                            group_id: 100,
                            object_id: 0,
                        },
                        variable_audio_catalog_json(),
                    ),
                    (
                        Location {
                            group_id: 100,
                            object_id: 1,
                        },
                        variable_catalog_delta_json(),
                    ),
                ],
            )
            .await;

            let fragment = "msf:moq-example--catalog&cat=token&label=hello&delta-label=world";
            let resolution = tokio::time::timeout(
                CATALOG_TIMEOUT + Duration::from_secs(2),
                receive_catalog(
                    &mut acceptor,
                    &data_plane,
                    subscribed.request_id,
                    subscribed.track_alias,
                    test_track_namespace(),
                    None,
                    &[],
                    fragment,
                ),
            )
            .await
            .expect("上限時間内に catalog を解決すること")
            .expect("subgroup stream から catalog を取得できること");
            let catalog = resolution
                .state
                .catalog()
                .expect("catalog が適用されていること");
            assert_variable_catalog_applied(catalog);
        })
        .await;
    }

    /// 不正な変数参照が catalog のデコードエラーとして返ること
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_catalog_fetch_stream_rejects_an_invalid_variable_reference() {
        run_with_timeout(async {
        let (mut peer, mut client, mut acceptor) = connect_pair().await;
        let subscribed = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
        let data_plane = client.data_plane();
        let invalid = br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1","label":"%unclosed"}]}"#.to_vec();
        send_catalog_fill_fetch_stream(
            &mut peer,
            subscribed.request_id,
            &[(
                Location {
                    group_id: 100,
                    object_id: 0,
                },
                invalid,
            )],
        )
        .await;

        let (stream_id, mut stream, buf) = accept_data_stream(&mut acceptor, &data_plane).await;
        let error = read_catalog_fetch_stream(
            &mut stream,
            &data_plane,
            stream_id,
            &buf,
            subscribed.request_id,
            None,
            "msf:moq-example--catalog",
        )
        .await
        .expect_err("不正な変数参照はデコードエラーになること");
        assert!(
            matches!(
                &error,
                Error::Moqt(shiguredo_moqt::error::MessageError::InvalidCatalog(reason))
                    if reason.contains("unclosed variable reference")
            ),
            "変数参照の誤りが InvalidCatalog として返ること: {error:?}"
        );
    })
    .await;
    }
}

/// `CATALOG_TIMEOUT` までに catalog が決まらない場合だけ `receive_catalog` が Err になること
///
/// 期限より前に終わらない (短い期限に変える退行を検出する) ことと、期限切れの理由が
/// エラーに残ることを併せて確認する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receive_catalog_returns_an_error_when_no_catalog_arrives_before_the_timeout() {
    run_with_timeout(async {
        let (mut peer, mut client, mut acceptor) = connect_pair().await;
        let subscribed = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
        let data_plane = client.data_plane();
        // peer は data stream を 1 本も開かない。catalog は決まらない
        let started = Instant::now();
        let resolution = tokio::time::timeout(
            CATALOG_TIMEOUT + Duration::from_secs(2),
            receive_catalog(
                &mut acceptor,
                &data_plane,
                subscribed.request_id,
                subscribed.track_alias,
                test_track_namespace(),
                None,
                &[],
                "",
            ),
        )
        .await
        .expect("上限時間内に終了すること");
        let error = match resolution {
            Ok(_) => panic!("catalog が届かないため Err になること"),
            Err(error) => error,
        };
        // CATALOG_TIMEOUT は 5 秒固定である。期限を短くする退行を検出できるよう、
        // 定数ではなく期待する値 (5 秒) を直接固定する
        assert!(
            started.elapsed() >= Duration::from_secs(4),
            "CATALOG_TIMEOUT (5 秒) まで待ってから Err にすること: elapsed={:?}",
            started.elapsed()
        );
        // エラー文言は契約として固定する
        assert!(
            error
                .to_string()
                .contains("catalog did not arrive within 5000ms"),
            "5 秒の期限切れが分かるエラーであること: {error}"
        );
    })
    .await;
}

/// `read_catalog_fetch_stream` が request ID 不一致、デコード失敗、RESET を Err にすること
///
/// `receive_catalog` はこれらの Err を警告に変えて購読で届く catalog を待つため、
/// 関数自身は失敗を Err で返す契約であることを固定する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_catalog_fetch_stream_reports_mismatch_decode_failure_and_reset() {
    run_with_timeout(async {
        let (mut peer, mut client, mut acceptor) = connect_pair().await;
        let catalog = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
        // request ID 不一致を作るため、別の購読 (映像) の Request ID を使う
        let video = subscribe_with_peer(
            &mut client,
            &mut peer,
            &SubscribeTarget {
                namespace: test_track_namespace(),
                track_name: b"video".to_vec(),
                auth_tokens: SubscribeAuthTokens::UrlTokens,
            },
            video_subscribe_parameters(None),
            8,
            MessageParameters::new(),
        )
        .await;
        let data_plane = client.data_plane();

        // (1) request ID の不一致
        send_fill_fetch_header_only(&mut peer, video.request_id).await;
        let (stream_id, mut stream, buf) = accept_data_stream(&mut acceptor, &data_plane).await;
        let error = read_catalog_fetch_stream(
            &mut stream,
            &data_plane,
            stream_id,
            &buf,
            catalog.request_id,
            None,
            "",
        )
        .await
        .expect_err("request ID が一致しない fill は Err になること");
        // エラー文言は契約として固定する
        assert!(
            error.to_string().contains("unexpected fetch request_id"),
            "request ID の不一致が分かるエラーであること: {error}"
        );

        // (2) カタログとしてデコードできない payload
        send_catalog_fill_fetch_stream(
            &mut peer,
            catalog.request_id,
            &[(
                Location {
                    group_id: 100,
                    object_id: 0,
                },
                b"not a catalog".to_vec(),
            )],
        )
        .await;
        let (stream_id, mut stream, buf) = accept_data_stream(&mut acceptor, &data_plane).await;
        let error = read_catalog_fetch_stream(
            &mut stream,
            &data_plane,
            stream_id,
            &buf,
            catalog.request_id,
            None,
            "",
        )
        .await
        .expect_err("カタログでない payload は Err になること");
        assert!(
            error.to_string().contains("invalid MSF catalog"),
            "デコード失敗が分かるエラーであること: {error}"
        );

        // (3) FETCH_HEADER の途中での RESET_STREAM
        //
        // stream type を client に読ませてから RESET_STREAM する必要があるため、
        // peer はいったん stream を開いたまま type だけを送り、client が type を
        // 読んだ後に reset する。RESET_STREAM は未配送のデータを破棄しうるため
        // (RFC 9000 §3.2)、type を送った直後に reset すると client からは type の
        // 前の終端に見えうる。
        let mut fill_stream = peer
            .open_uni_send_stream()
            .await
            .expect("fill fetch stream を開けること");
        // FETCH_HEADER の type だけを送る
        // (draft-ietf-moq-transport-23 §11.4.1 (Fetch Header))
        let mut stream_type = Vec::new();
        shiguredo_moqt::varint::encode(shiguredo_moqt::stream::FETCH_HEADER_TYPE, &mut stream_type);
        fill_stream
            .send(Bytes::from(stream_type))
            .await
            .expect("stream type だけを送れること");
        let (stream_id, mut stream, buf) = accept_data_stream(&mut acceptor, &data_plane).await;
        fill_stream
            .reset(STREAM_CANCELLED, None)
            .await
            .expect("FETCH_HEADER の前で RESET_STREAM できること");
        let error = read_catalog_fetch_stream(
            &mut stream,
            &data_plane,
            stream_id,
            &buf,
            catalog.request_id,
            None,
            "",
        )
        .await
        .expect_err("FETCH_HEADER の前の RESET_STREAM は Err になること");
        assert!(
            error
                .to_string()
                .contains("stream closed before fetch header"),
            "RESET_STREAM による途中断端が分かるエラーであること: {error}"
        );
    })
    .await;
}

/// fill fetch stream が失敗しても `receive_catalog` が購読の catalog を待つこと
///
/// request ID 不一致、デコード失敗、RESET をすべて先に送り、catalog を送らずに
/// `receive_catalog` を呼ぶ。どれも購読の失敗ではないため、`receive_catalog` は警告に
/// 留めて購読で届く catalog を待ち続け、CATALOG_TIMEOUT で期限切れの Err を返す。
/// 失敗を Err に伝播させる退行は期限より前に別のエラーで返るため、待ち時間と
/// エラー文言で検出できる。その後に購読側の catalog を送り、同じ購読で解決できる
/// ことまで確認する。
///
/// 内部エラー文字列は、警告ログと原因の切り分けのための契約として固定する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn receive_catalog_continues_after_a_failed_fill_fetch_stream() {
    run_with_timeout(async {
        let (mut peer, mut client, mut acceptor) = connect_pair().await;
        let catalog = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
        // request ID 不一致の相手として使う別購読
        let video = subscribe_with_peer(
            &mut client,
            &mut peer,
            &SubscribeTarget {
                namespace: test_track_namespace(),
                track_name: b"video".to_vec(),
                auth_tokens: SubscribeAuthTokens::UrlTokens,
            },
            video_subscribe_parameters(None),
            8,
            MessageParameters::new(),
        )
        .await;
        let data_plane = client.data_plane();

        // 1. FETCH_HEADER の Request ID が購読のものと一致しない
        send_fill_fetch_header_only(&mut peer, video.request_id).await;
        // 2. カタログとしてデコードできない payload
        send_catalog_fill_fetch_stream(
            &mut peer,
            catalog.request_id,
            &[(
                Location {
                    group_id: 100,
                    object_id: 0,
                },
                b"not a catalog".to_vec(),
            )],
        )
        .await;
        // 3. FETCH_HEADER の途中での RESET_STREAM
        reset_fill_fetch_stream_after_type(&mut peer).await;

        // 3 本の fill fetch stream の失敗をすべて処理したうえで catalog を待ち続け、
        // 期限切れの Err になること。どれかを Err に伝播させると期限より前に返る
        let started = Instant::now();
        let resolution = tokio::time::timeout(
            CATALOG_TIMEOUT + Duration::from_secs(2),
            receive_catalog(
                &mut acceptor,
                &data_plane,
                catalog.request_id,
                catalog.track_alias,
                test_track_namespace(),
                None,
                &[],
                "",
            ),
        )
        .await
        .expect("上限時間内に終了すること");
        let error = match resolution {
            Ok(_) => panic!("catalog が届かないため Err になること"),
            Err(error) => error,
        };
        assert!(
            started.elapsed() >= Duration::from_secs(4),
            "fill の失敗を Err にせず CATALOG_TIMEOUT (5 秒) まで待つこと: elapsed={:?}",
            started.elapsed()
        );
        assert!(
            error
                .to_string()
                .contains("catalog did not arrive within 5000ms"),
            "fill の失敗ではなく期限切れが分かるエラーであること: {error}"
        );

        // 購読側で完全な catalog を届ける。警告に留めた購読は生きたままなので、
        // 同じ client の receive_catalog でもう一度解決できる
        send_catalog_subgroup_stream(
            &mut peer,
            catalog.track_alias,
            &[(
                Location {
                    group_id: 100,
                    object_id: 0,
                },
                audio_catalog_json(),
            )],
        )
        .await;
        let resolution = tokio::time::timeout(
            CATALOG_TIMEOUT,
            receive_catalog(
                &mut acceptor,
                &data_plane,
                catalog.request_id,
                catalog.track_alias,
                test_track_namespace(),
                None,
                &[],
                "",
            ),
        )
        .await
        .expect("上限時間内に catalog を解決すること")
        .expect("購読側の catalog で解決できること");
        assert_eq!(
            track_names(resolution.state.catalog().expect("catalog があること")),
            "audio",
            "fill の失敗後も購読側の catalog が適用されること"
        );
    })
    .await;
}

/// `apply_catalog_object` が MSF の不変条件に反する delta を Err にすること
///
/// 同じ (namespace, name) の track を add する delta は track の一意性 MUST に反する
/// ため、カタログを変更せず Err を返す (draft-ietf-moq-msf-02 §5.2.3)。
#[test]
fn apply_catalog_object_rejects_an_invalid_delta() {
    let mut state = MsfCatalogReceiver::new(test_track_namespace());
    let full = MsfCatalogObject::decode_with_compression(
        Location {
            group_id: 100,
            object_id: 0,
        },
        &audio_catalog_json(),
        MsfCompression::None,
        "",
    )
    .expect("独立カタログをデコードできること");
    apply_catalog_object(&mut state, full).expect("独立カタログを適用できること");
    let invalid = MsfCatalogObject::decode_with_compression(
        Location {
            group_id: 100,
            object_id: 1,
        },
        &catalog_delta_json("audio"),
        MsfCompression::None,
        "",
    )
    .expect("delta をデコードできること");
    let error = apply_catalog_object(&mut state, invalid)
        .expect_err("同じ track を add する delta は Err になること");
    // エラー文言は契約として固定する
    assert!(
        error.to_string().contains("already exists"),
        "track の重複が分かるエラーであること: {error}"
    );
    assert_eq!(
        track_names(state.catalog().expect("catalog が残っていること")),
        "audio",
        "適用に失敗した delta でカタログを変えないこと"
    );
}

/// `read_catalog_subgroup_stream` が catalog alias 以外の subgroup stream を
/// 読み捨てること
///
/// catalog track 以外の alias の stream は catalog の Object ではない
/// (`read_catalog_subgroup_stream` の alias 判定)。中身を適用しないことを、別の
/// track 名を持つ偽カタログと本物のカタログを並べて確認する。
///
/// 2 本の stream の到着順は保証されないため、先に送った偽カタログの stream を client 側で
/// 受理して読み切ってから本物を送る。これにより、本物の stream が先に処理されて
/// alias 判定を踏まない経路を排除する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_catalog_subgroup_stream_discards_another_alias() {
    run_with_timeout(async {
        let (mut peer, mut client, mut acceptor) = connect_pair().await;
        let catalog = subscribe_catalog_with_peer(&mut client, &mut peer, 7).await;
        // 別 alias の stream を「登録済みの alias」にするため、映像も購読しておく。
        // 未知 alias の stream は Session が受理しないため、alias の判定だけを
        // 検証できない
        let video = subscribe_with_peer(
            &mut client,
            &mut peer,
            &SubscribeTarget {
                namespace: test_track_namespace(),
                track_name: b"video".to_vec(),
                auth_tokens: SubscribeAuthTokens::UrlTokens,
            },
            video_subscribe_parameters(None),
            8,
            MessageParameters::new(),
        )
        .await;
        let data_plane = client.data_plane();
        let spurious_catalog = br#"{"version":"draft-02","tracks":[{"name":"spurious","packaging":"loc","isLive":true}]}"#.to_vec();
        send_catalog_subgroup_stream(
            &mut peer,
            video.track_alias,
            &[(
                Location {
                    group_id: 100,
                    object_id: 0,
                },
                spurious_catalog,
            )],
        )
        .await;

        // 偽カタログの stream を受理して読み切る。catalog alias ではないため
        // Object を 1 つも返さず、Session は stream の終端を会計できる
        let (stream_id, mut stream, buf) =
            accept_data_stream(&mut acceptor, &data_plane).await;
        let discarded = read_catalog_subgroup_stream(
            &mut stream,
            &data_plane,
            stream_id,
            &buf,
            catalog.track_alias,
            None,
            "",
        )
        .await
        .expect("別 alias の subgroup stream は Err にせず読み捨てること");
        assert!(
            discarded.is_empty(),
            "別 alias の subgroup stream から catalog Object を取り出さないこと"
        );

        // 本物の catalog を送り、receive_catalog が解決すること
        send_catalog_subgroup_stream(
            &mut peer,
            catalog.track_alias,
            &[(
                Location {
                    group_id: 100,
                    object_id: 0,
                },
                audio_catalog_json(),
            )],
        )
        .await;
        let resolution = tokio::time::timeout(
            CATALOG_TIMEOUT + Duration::from_secs(2),
            receive_catalog(
                &mut acceptor,
                &data_plane,
                catalog.request_id,
                catalog.track_alias,
                test_track_namespace(),
                None,
                &[],
                "",
            ),
        )
        .await
        .expect("上限時間内に catalog を解決すること")
        .expect("catalog alias の stream から catalog を取得できること");
        assert_eq!(
            track_names(resolution.state.catalog().expect("catalog があること")),
            "audio",
            "別 alias の subgroup stream は読み捨てること"
        );
    })
    .await;
}

/// `resubscribe_tracks` が移行先で catalog / 映像 / 音声を張り直すこと
///
/// 次の 3 点を固定する。
///
/// - catalog は FILL_PARAMETERS 付きで購読する (移行中に更新された完全な catalog を
///   fill で受け直すため。draft-ietf-moq-transport-23 §3.4 / §3.5)
/// - 映像は購読後に SUBSCRIBER_PRIORITY の REQUEST_UPDATE を送り、直近 Group の
///   FETCH を発行する (起動時と同じ手順)
/// - 映像 / 音声の購読に FILL_PARAMETERS は載せず、音声の明示 FETCH は発行しない
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resubscribe_tracks_establishes_catalog_video_and_audio() {
    run_with_timeout(async {
        let (mut peer, mut client, _acceptor) = connect_pair().await;
        let plan = ResubscribePlan {
            catalog_namespace: Some(test_track_namespace()),
            video: Some(SubscribeTarget {
                namespace: test_track_namespace(),
                track_name: b"video".to_vec(),
                auth_tokens: SubscribeAuthTokens::UrlTokens,
            }),
            audio: Some(SubscribeTarget {
                namespace: test_track_namespace(),
                track_name: b"audio".to_vec(),
                auth_tokens: SubscribeAuthTokens::UrlTokens,
            }),
            sap_timeline: None,
            rendezvous_timeout_ms: 10_000,
        };
        let last_locations = LastReceivedLocations {
            catalog: None,
            video: Some(Location {
                group_id: 5,
                object_id: 2,
            }),
            audio: Some(Location {
                group_id: 7,
                object_id: 0,
            }),
            sap_timeline: None,
        };
        // SUBSCRIBE_OK の LARGEST_OBJECT を (6, 3) にして、直近 4 Group の FETCH を
        // 発行させる。映像の再開位置は最後に受信した (5, 2)
        let mut video_ok_parameters = MessageParameters::new();
        video_ok_parameters.set_largest_object(6, 3);
        let (resubscribed, (catalog_request_id, video_fetch_request_id)) = tokio::join!(
            resubscribe_tracks(&mut client, &plan, &last_locations),
            async {
                // catalog 購読: FILL_PARAMETERS 付きで Next Object から
                let catalog = accept_subscription(&mut peer, 11, MessageParameters::new()).await;
                assert!(
                    catalog.parameters.fill_parameters().is_some(),
                    "移行先の catalog 購読に FILL_PARAMETERS を載せること"
                );
                assert_eq!(
                    rendezvous_timeout_of(&catalog.parameters),
                    Some(10_000),
                    "移行先の catalog 購読にも RENDEZVOUS_TIMEOUT を載せること"
                );
                assert_eq!(
                    catalog
                        .parameters
                        .location_filter_typed()
                        .expect("catalog の LOCATION_FILTER を読めること"),
                    Some(LocationFilter::NextObject),
                    "catalog の購読は Next Object から始めること"
                );

                // 映像購読: FILL_PARAMETERS なし・最後の位置から Absolute Start
                let video = accept_subscription(&mut peer, 12, video_ok_parameters).await;
                // SUBSCRIBE_OK の LARGEST_OBJECT (6, 3) で FETCH を発行させるが、
                // publisher が Object を publish 済みでない track への FETCH は
                // Session が INVALID_RANGE で自動拒否する。FETCH を受理させるため、
                // SUBSCRIBE_OK の直後に publish 済みの Location を記録する
                peer.note_published_object(video.request_id, 6, 3)
                    .expect("映像の publish 済み Location を記録できること");
                assert!(
                    video.parameters.fill_parameters().is_none(),
                    "映像の購読に FILL_PARAMETERS を載せないこと"
                );
                assert_eq!(
                    rendezvous_timeout_of(&video.parameters),
                    Some(10_000),
                    "移行先の映像購読にも RENDEZVOUS_TIMEOUT を載せること"
                );
                assert_eq!(
                    video
                        .parameters
                        .location_filter_typed()
                        .expect("映像の LOCATION_FILTER を読めること"),
                    Some(LocationFilter::AbsoluteStart {
                        start: Location {
                            group_id: 5,
                            object_id: 2,
                        },
                    }),
                    "映像の再購読は最後に受信した位置から始めること"
                );
                assert_eq!(
                    video.parameters.new_group_request(),
                    Some(0),
                    "映像の購読で新しい Group を要求すること"
                );

                // REQUEST_UPDATE (SUBSCRIBER_PRIORITY=192) を request stream で観測する
                let update = peer
                    .recv_request_stream_message(video.request_id)
                    .await
                    .expect("映像の request stream を読めること");
                match update {
                    RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) => {
                        assert_ne!(
                            update.request_id, video.request_id,
                            "REQUEST_UPDATE は購読とは別の Request ID を消費すること"
                        );
                        assert_eq!(
                            update.parameters.subscriber_priority(),
                            Some(192),
                            "映像の SUBSCRIBER_PRIORITY を 192 に更新すること"
                        );
                    }
                    other => panic!("REQUEST_UPDATE が届くこと: {other:?}"),
                }

                // 映像にだけ直近 Group の FETCH が発行される
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("FETCH の request stream を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert_eq!(
                    fetch.track_namespace,
                    test_track_namespace(),
                    "FETCH の namespace が映像の購読と同じであること"
                );
                assert_eq!(
                    fetch.track_name,
                    b"video".to_vec(),
                    "FETCH の track 名が映像であること (音声の明示 FETCH は無い)"
                );
                assert_eq!(
                    fetch
                        .parameters
                        .location_filter_typed()
                        .expect("FETCH の LOCATION_FILTER を読めること"),
                    Some(LocationFilter::AbsoluteRangeWithEnd {
                        start: Location {
                            group_id: 3,
                            object_id: 0,
                        },
                        end_group_delta: 3,
                        end_object: 3,
                    }),
                    "Largest Object (6, 3) を含む直近 4 Group を要求すること"
                );
                let video_fetch_request_id = fetch.request_id;

                // 音声購読: FILL_PARAMETERS なし・最後の位置から Absolute Start
                let audio = accept_subscription(&mut peer, 13, MessageParameters::new()).await;
                assert!(
                    audio.parameters.fill_parameters().is_none(),
                    "音声の購読に FILL_PARAMETERS を載せないこと"
                );
                assert_eq!(
                    rendezvous_timeout_of(&audio.parameters),
                    Some(10_000),
                    "移行先の音声購読にも RENDEZVOUS_TIMEOUT を載せること"
                );
                assert_eq!(
                    audio
                        .parameters
                        .location_filter_typed()
                        .expect("音声の LOCATION_FILTER を読めること"),
                    Some(LocationFilter::AbsoluteStart {
                        start: Location {
                            group_id: 7,
                            object_id: 0,
                        },
                    }),
                    "音声の再購読は最後に受信した位置から始めること"
                );
                (catalog.request_id, video_fetch_request_id)
            },
        );
        let resubscribed = resubscribed.expect("移行先の購読を張り直せること");
        assert_eq!(
            resubscribed.catalog.as_ref().map(|sub| sub.track_alias),
            Some(11),
            "catalog の購読を張り直すこと"
        );
        assert_eq!(
            resubscribed.video.as_ref().map(|sub| sub.track_alias),
            Some(12),
            "映像の購読を張り直すこと"
        );
        assert_eq!(
            resubscribed.audio.as_ref().map(|sub| sub.track_alias),
            Some(13),
            "音声の購読を張り直すこと"
        );
        assert_eq!(
            resubscribed.fetch_requests.len(),
            1,
            "発行した FETCH は映像の 1 本だけであること (音声の明示 FETCH は無い)"
        );
        assert_eq!(
            resubscribed
                .fetch_requests
                .get(&video_fetch_request_id)
                .map(|request| request.target.track_name.clone()),
            Some(b"video".to_vec()),
            "FETCH の再発行指定が映像を指すこと"
        );
        assert_eq!(
            resubscribed.fetch_targets.get(&video_fetch_request_id),
            Some(&FetchTarget::Video),
            "映像の FETCH 応答の配送先を返すこと"
        );
        assert_eq!(
            resubscribed.fetch_targets.get(&catalog_request_id),
            Some(&FetchTarget::Catalog),
            "catalog 購読の fill fetch stream をカタログとして適用する対応を返すこと"
        );
    })
    .await;
}

/// `--subscribe-tracks` で SUBSCRIBE_TRACKS を送り、video / audio の PUBLISH を
/// 再生に使うこと
///
/// 次の 5 点を固定する。
///
/// - catalog は SUBSCRIBE で取得するが、video / audio の SUBSCRIBE は送らない
/// - SUBSCRIBE_TRACKS には RENDEZVOUS_TIMEOUT を載せない (§3.6.2)
/// - 選択した video / audio の Full Track Name の PUBLISH に PUBLISH_OK を返す
/// - 受理した PUBLISH の alias で届く Object が復号されてフレームになる
/// - PUBLISH 購読の Request ID を video_request_id / audio_request_id に入れない
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_accepts_a_publish_for_subscribe_tracks() {
    run_with_timeout(async {
        // run の受理ログを取り逃さないよう、pipeline の起動前に購読する
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        // 既定値と区別できる値にして、設定が SUBSCRIBE まで届くことを確かめる
        config.rendezvous_timeout_ms = 12_345;
        let pipeline = RunningPipeline::start_with_config(config);
        let packet = encode_opus_silence(48_000, 1);
        let keyframe = encode_vp8_keyframe(640, 480);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            assert_eq!(
                peer.peer_max_filter_ranges(),
                None,
                "moq-sub の SETUP には MAX_FILTER_RANGES を載せないこと"
            );

            // catalog 購読: RENDEZVOUS_TIMEOUT を載せ、fill fetch stream で
            // video / audio を含む独立カタログを届ける
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            assert_eq!(
                rendezvous_timeout_of(&catalog.parameters),
                Some(12_345),
                "catalog の SUBSCRIBE に RENDEZVOUS_TIMEOUT を載せること"
            );
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(640, 480),
                )],
            )
            .await;

            // video / audio の SUBSCRIBE は送らず、SUBSCRIBE_TRACKS が次に届く
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
            };
            assert_eq!(
                tracks.track_namespace,
                test_track_namespace(),
                "SUBSCRIBE_TRACKS の prefix が --namespace と同じであること"
            );
            assert_eq!(
                rendezvous_timeout_of(&tracks.parameters),
                None,
                "SUBSCRIBE_TRACKS に RENDEZVOUS_TIMEOUT を載せないこと"
            );
            peer.send_request_ok(tracks.request_id)
                .await
                .expect("SUBSCRIBE_TRACKS_OK を返せること");

            // 選択した video の PUBLISH を返し、PUBLISH_OK を待つ
            let video_request_id = peer
                .next_request_id()
                .expect("PUBLISH の Request ID を採番できること");
            let mut video_parameters = MessageParameters::new();
            video_parameters.push(MessageParameter {
                param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                value: MessageParameterValue::VarInt(tracks.request_id),
            });
            // PUBLISH の LARGEST_OBJECT を購読境界に使い、それより前の Group を
            // 再生しないことを確かめる
            video_parameters.set_largest_object(0, 0);
            peer.send_request_start(ControlMessage::Publish(Publish {
                request_id: video_request_id,
                track_namespace: test_track_namespace(),
                track_name: b"video".to_vec(),
                track_alias: 42,
                parameters: video_parameters,
                track_properties: TrackProperties::new(),
            }))
            .await
            .expect("video の PUBLISH を送れること");
            let response = peer
                .recv_response(video_request_id)
                .await
                .expect("video の PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "video の PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );

            // 選択した audio の PUBLISH を返し、PUBLISH_OK を待つ
            let audio_request_id = peer
                .next_request_id()
                .expect("PUBLISH の Request ID を採番できること");
            let mut audio_parameters = MessageParameters::new();
            audio_parameters.push(MessageParameter {
                param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                value: MessageParameterValue::VarInt(tracks.request_id),
            });
            peer.send_request_start(ControlMessage::Publish(Publish {
                request_id: audio_request_id,
                track_namespace: test_track_namespace(),
                track_name: b"audio".to_vec(),
                track_alias: 43,
                parameters: audio_parameters,
                track_properties: TrackProperties::new(),
            }))
            .await
            .expect("audio の PUBLISH を送れること");
            let response = peer
                .recv_response(audio_request_id)
                .await
                .expect("audio の PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "audio の PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );

            // 選択していない Track と、同じ役割の 2 つ目以降の PUBLISH も受理して読み捨てる
            for (track_name, alias) in [(b"extra".to_vec(), 44u64), (b"video2".to_vec(), 45u64)] {
                let request_id = peer
                    .next_request_id()
                    .expect("PUBLISH の Request ID を採番できること");
                let mut parameters = MessageParameters::new();
                parameters.push(MessageParameter {
                    param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                    value: MessageParameterValue::VarInt(tracks.request_id),
                });
                peer.send_request_start(ControlMessage::Publish(Publish {
                    request_id,
                    track_namespace: test_track_namespace(),
                    track_name,
                    track_alias: alias,
                    parameters,
                    track_properties: TrackProperties::new(),
                }))
                .await
                .expect("追加の PUBLISH を送れること");
                let response = peer
                    .recv_response(request_id)
                    .await
                    .expect("追加の PUBLISH への応答を読めること");
                assert!(
                    matches!(response, ControlMessage::RequestOk(_)),
                    "追加の PUBLISH が PUBLISH_OK で受理されること: {response:?}"
                );
            }

            // PUBLISH の alias で届く Object が復号されて再生経路へ流れる
            send_audio_subgroup_stream(&mut peer, 44, 0, 0, 0, &packet).await;
            send_audio_subgroup_stream(&mut peer, 45, 0, 0, 0, &packet).await;
            send_video_subgroup_stream(&mut peer, 42, 0, 0, 0, &keyframe).await;
            send_video_subgroup_stream(&mut peer, 42, 1, 0, 90_000, &keyframe).await;
            send_audio_subgroup_stream(&mut peer, 43, 0, 0, 0, &packet).await;

            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(&mut run_logs, "Accepted PUBLISH for SUBSCRIBE_TRACKS").await;
        let video = pipeline.next_video().await;
        assert_eq!(video.width, 640, "catalog の解像度で映像が復号されること");
        assert_eq!(video.height, 480, "catalog の解像度で映像が復号されること");
        assert_eq!(
            video.timestamp_us,
            Some(1_000_000),
            "PUBLISH の LARGEST_OBJECT より前の Group を捨て、次の Group を再生すること"
        );
        let frame = pipeline.next_audio().await;
        assert_eq!(
            frame.pts_us, 0,
            "audio の PUBLISH 由来の Object が再生されること"
        );
        let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
        pipeline.finish().await.expect("run が正常終了すること");
        assert!(
            drain_audio(&audio_rx).is_empty(),
            "届いた音声 Object が 1 つだけであること"
        );
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// SUBSCRIBE_TRACKS が REQUEST_ERROR で拒否されたら、選択した video / audio を
/// 従来の SUBSCRIBE 再生へフォールバックすること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_falls_back_to_subscribe_when_subscribe_tracks_is_rejected() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let packet = encode_opus_silence(48_000, 1);
        let keyframe = encode_vp8_keyframe(640, 480);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(640, 480),
                )],
            )
            .await;
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_request_error(
                tracks.request_id,
                shiguredo_moqt::error::REQUEST_NOT_SUPPORTED,
                0,
                "subscribe tracks is not supported",
            )
            .await
            .expect("SUBSCRIBE_TRACKS を REQUEST_ERROR で拒否できること");

            let mut video_alias = None;
            let mut audio_alias = None;
            for alias in [11u64, 12u64] {
                let subscribe =
                    accept_subscription(&mut peer, alias, MessageParameters::new()).await;
                if subscribe.track_name == b"video" {
                    video_alias = Some(alias);
                } else if subscribe.track_name == b"audio" {
                    audio_alias = Some(alias);
                }
            }
            let video_alias = video_alias.expect("映像の SUBSCRIBE が届くこと");
            let audio_alias = audio_alias.expect("音声の SUBSCRIBE が届くこと");
            send_video_subgroup_stream(&mut peer, video_alias, 0, 0, 0, &keyframe).await;
            send_audio_subgroup_stream(&mut peer, audio_alias, 0, 0, 0, &packet).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(&mut run_logs, "Failed to send SUBSCRIBE_TRACKS").await;
        let video = pipeline.next_video().await;
        assert_eq!(video.width, 640, "フォールバックした映像が復号されること");
        let frame = pipeline.next_audio().await;
        assert_eq!(frame.pts_us, 0, "フォールバックした音声が再生されること");
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// 選択した Track の PUBLISH_SKIPPED を受けたら、その Track を SUBSCRIBE へ
/// フォールバックすること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_falls_back_to_subscribe_when_publish_is_skipped() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let packet = encode_opus_silence(48_000, 1);
        let keyframe = encode_vp8_keyframe(640, 480);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(640, 480),
                )],
            )
            .await;
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_request_ok(tracks.request_id)
                .await
                .expect("SUBSCRIBE_TRACKS_OK を返せること");
            for track_name in [b"video".to_vec(), b"audio".to_vec()] {
                peer.send_accepted_request_message(
                    tracks.request_id,
                    ControlMessage::PublishSkipped(PublishSkipped {
                        track_namespace_suffix: TrackNamespace::new(Vec::new())
                            .expect("空の namespace suffix を作れること"),
                        track_name,
                    }),
                )
                .await
                .expect("PUBLISH_SKIPPED を送れること");
            }

            let mut video_alias = None;
            let mut audio_alias = None;
            for alias in [11u64, 12u64] {
                let subscribe =
                    accept_subscription(&mut peer, alias, MessageParameters::new()).await;
                if subscribe.track_name == b"video" {
                    video_alias = Some(alias);
                } else if subscribe.track_name == b"audio" {
                    audio_alias = Some(alias);
                }
            }
            let video_alias = video_alias.expect("映像の SUBSCRIBE が届くこと");
            let audio_alias = audio_alias.expect("音声の SUBSCRIBE が届くこと");
            send_video_subgroup_stream(&mut peer, video_alias, 0, 0, 0, &keyframe).await;
            send_audio_subgroup_stream(&mut peer, audio_alias, 0, 0, 0, &packet).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(&mut run_logs, "PUBLISH_SKIPPED for a selected track").await;
        let video = pipeline.next_video().await;
        assert_eq!(video.width, 640, "フォールバックした映像が復号されること");
        let frame = pipeline.next_audio().await;
        assert_eq!(frame.pts_us, 0, "フォールバックした音声が再生されること");
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// 選択した Track の namespace が --namespace の外なら、PUBLISH を待たずに
/// SUBSCRIBE へフォールバックすること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_falls_back_to_subscribe_for_a_track_outside_the_namespace_prefix() {
    run_with_timeout(async {
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let packet = encode_opus_silence(48_000, 1);
        let keyframe = encode_vp8_keyframe(640, 480);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json_with_track_namespace("other"),
                )],
            )
            .await;
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_request_ok(tracks.request_id)
                .await
                .expect("SUBSCRIBE_TRACKS_OK を返せること");

            let mut video_alias = None;
            let mut audio_alias = None;
            for alias in [11u64, 12u64] {
                let subscribe =
                    accept_subscription(&mut peer, alias, MessageParameters::new()).await;
                if subscribe.track_name == b"video" {
                    video_alias = Some(alias);
                } else if subscribe.track_name == b"audio" {
                    audio_alias = Some(alias);
                }
            }
            let video_alias = video_alias.expect("映像の SUBSCRIBE が届くこと");
            let audio_alias = audio_alias.expect("音声の SUBSCRIBE が届くこと");
            send_video_subgroup_stream(&mut peer, video_alias, 0, 0, 0, &keyframe).await;
            send_audio_subgroup_stream(&mut peer, audio_alias, 0, 0, 0, &packet).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        let video = pipeline.next_video().await;
        assert_eq!(video.width, 640, "フォールバックした映像が復号されること");
        let frame = pipeline.next_audio().await;
        assert_eq!(frame.pts_us, 0, "フォールバックした音声が再生されること");
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// PUBLISH の Track Property から cmaf の CMAF Header を解決して映像を復号すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_initializes_cmaf_from_publish_track_properties() {
    run_with_timeout(async {
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let keyframe = encode_vp8_keyframe(64, 48);
        let (video_init, video_chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, keyframe.as_slice())]],
        );
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let catalog_json = br#"{"version":"draft-02","tracks":[{"name":"video","packaging":"cmaf","isLive":true,"role":"video","codec":"vp8","bitrate":500000,"width":64,"height":48,"framerate":30,"initRef":"init-video"}],"initDataList":[{"id":"init-video","type":"track-property","data":"0x0D"}]}"#
            .to_vec();
        let peer = tokio::spawn(async move {
            let mut peer = server
                .accept()
                .await
                .expect("client の接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    catalog_json,
                )],
            )
            .await;
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_request_ok(tracks.request_id)
                .await
                .expect("SUBSCRIBE_TRACKS_OK を返せること");
            let publish_request_id = peer
                .next_request_id()
                .expect("PUBLISH の Request ID を採番できること");
            let mut parameters = MessageParameters::new();
            parameters.push(MessageParameter {
                param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                value: MessageParameterValue::VarInt(tracks.request_id),
            });
            peer.send_request_start(ControlMessage::Publish(Publish {
                request_id: publish_request_id,
                track_namespace: test_track_namespace(),
                track_name: b"video".to_vec(),
                track_alias: 42,
                parameters,
                track_properties: track_properties_with_bytes(PROP_VIDEO_CONFIG, video_init),
            }))
            .await
            .expect("video の PUBLISH を送れること");
            let response = peer
                .recv_response(publish_request_id)
                .await
                .expect("video の PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "video の PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );
            send_cmaf_object_subgroup_stream(&mut peer, 42, 0, 0, &video_chunks[0], false).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        let frame = pipeline.next_video().await;
        assert!(
            frame.decoded_us > 0,
            "PUBLISH の Track Property の CMAF Header から映像を復号すること"
        );
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// 起動時に発行した映像 FETCH の応答 stream を読み、cache の Object を配送経路へ
/// 流すこと
///
/// SUBSCRIBE_OK の Largest Object (1, 0) から直近 4 Group を要求する。relay は
/// 要求範囲の先頭 (0, 0) を FETCH 応答で返し、moq-sub は購読境界 (1, 0) 以下として
/// 表示はしないが復号と配送判定まで通す。境界以下として落ちたことが
/// "Video delivery counters: before_boundary=1" のログで観測できる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_consumes_a_video_fetch_response_from_the_relay_cache() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let pipeline = RunningPipeline::start(server.local_addr());
        let packet = encode_vp8_keyframe(640, 480);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");

            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(640, 480),
                )],
            )
            .await;

            // Largest Object を (1, 0) にして直近 4 Group の FETCH を発行させる
            let mut video_ok_parameters = MessageParameters::new();
            video_ok_parameters.set_largest_object(1, 0);
            let video = accept_subscription(&mut peer, 8, video_ok_parameters).await;
            // 発行済みの Location を記録しないと Session が FETCH を INVALID_RANGE で
            // 自動拒否するため、FETCH を受理する前に記録する
            peer.note_published_object(video.request_id, 1, 0)
                .expect("映像の publish 済み Location を記録できること");
            let update = peer
                .recv_request_stream_message(video.request_id)
                .await
                .expect("映像の REQUEST_UPDATE を読めること");
            assert!(
                matches!(update, RequestStreamRead::Message(_)),
                "映像の request stream に REQUEST_UPDATE が届くこと: {update:?}"
            );

            let message = peer
                .recv_request_start()
                .await
                .expect("映像の FETCH を受理できること");
            let ControlMessage::Fetch(fetch) = message else {
                panic!("FETCH が request stream の先頭に届くこと: {message:?}");
            };
            assert_eq!(
                fetch
                    .parameters
                    .location_filter_typed()
                    .expect("FETCH の LOCATION_FILTER を読めること"),
                Some(LocationFilter::AbsoluteRangeWithEnd {
                    start: Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    end_group_delta: 1,
                    end_object: 0,
                }),
                "Largest Object (1, 0) を含む直近 4 Group を要求すること"
            );
            peer.send_fetch_ok_with_parameters(
                fetch.request_id,
                MessageParameters::new(),
                TrackProperties::new(),
            )
            .await
            .expect("FETCH_OK を返せること");
            // cache から取得した Group 0 のキーフレームを FETCH 応答で返す
            send_video_fetch_stream(
                &mut peer,
                fetch.request_id,
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                0,
                &packet,
            )
            .await;

            let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            assert_eq!(
                audio.track_name,
                b"audio".to_vec(),
                "音声の購読が FETCH の後も確立すること"
            );
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        // FETCH 応答の Object が復号と配送判定まで届いたことを、購読境界以下として
        // 落ちた累計のログで観測する
        wait_for_log(&mut run_logs, "Video delivery counters: before_boundary=1").await;
        let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
        pipeline.finish().await.expect("run が正常終了すること");
        assert!(
            drain_audio(&audio_rx).is_empty(),
            "音声 Object は届いていないこと"
        );
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// object モードの映像を受信し、Subgroup の到着順が入れ替わっても復号できること
///
/// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping): object モードの
/// publisher は 1 Object を 1 Subgroup に載せる。Group 内の Subgroup は到着順が
/// 保証されないため、delta (Object 1) をキーフレーム (Object 0) より先に届け、
/// 並べ替えて同じ復号器で 2 フレームを復号できることを確認する。catalog の
/// `packagingMetadata` が `streamMapping=object` を示すため、subscriber は
/// Group モードではなく object モードとして受信する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_decodes_object_mode_video_with_reordered_subgroups() {
    run_with_timeout(async {
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let pipeline = RunningPipeline::start(server.local_addr());
        let (keyframe, inter) =
            super::video_delivery_boundary_tests::encode_vp8_frames();
        let peer = tokio::spawn(async move {
            let mut peer = server
                .accept()
                .await
                .expect("client の接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");

            // object モードの映像 track だけを持つカタログを fill fetch stream で届ける
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            let catalog_json =
                br#"{"version":"draft-02","tracks":[{"name":"video","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":640,"height":480,"framerate":30,"packagingMetadata":"streamMapping=object"}]}"#
                    .to_vec();
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    catalog_json,
                )],
            )
            .await;

            let video = accept_subscription(&mut peer, 8, MessageParameters::new()).await;
            assert_eq!(
                video.track_name,
                b"video".to_vec(),
                "catalog の映像 track を購読すること"
            );
            // REQUEST_UPDATE は応答不要である。読んでから Object を送る
            let update = peer
                .recv_request_stream_message(video.request_id)
                .await
                .expect("映像の REQUEST_UPDATE を読めること");
            assert!(
                matches!(update, RequestStreamRead::Message(_)),
                "映像の request stream に REQUEST_UPDATE が届くこと: {update:?}"
            );

            // Group 内の Subgroup を到着順を逆にして送る。delta (Object 1) が先、
            // キーフレーム (Object 0) が後である
            send_video_object_subgroup_stream(
                &mut peer,
                8,
                4,
                1,
                90_000,
                false,
                &inter,
            )
            .await;
            send_video_object_subgroup_stream(
                &mut peer,
                8,
                4,
                0,
                0,
                true,
                &keyframe,
            )
            .await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        // 並べ替えの結果、キーフレーム → delta の順に 2 フレームが復号されること
        let first = pipeline.next_video().await;
        assert_eq!(
            first.timestamp_us,
            Some(0),
            "先に復号されるのはキーフレーム (Object 0) であること"
        );
        let second = pipeline.next_video().await;
        assert_eq!(
            second.timestamp_us,
            Some(1_000_000),
            "遅れて届いたキーフレームの後に delta (Object 1) を復号すること"
        );
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// `run` が catalog 取得から購読確立、shutdown までを完了すること
///
/// 音声 1 Object の受信経路は既存のテスト用 Opus データ (無音 20 ms フレーム) で
/// 確認する。shutdown では GOAWAY を送った後に NO_ERROR (0) で接続を閉じる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_completes_from_catalog_to_shutdown_with_an_audio_object() {
    run_with_timeout(async {
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let pipeline = RunningPipeline::start(server.local_addr());
        let packet = encode_opus_silence(48_000, 1);
        let peer = tokio::spawn(async move {
            let mut peer = server
                .accept()
                .await
                .expect("client の接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            // catalog を購読させ、fill fetch stream で完全なカタログを届ける
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    audio_catalog_json(),
                )],
            )
            .await;
            // 音声を購読させ、音声 Object を 1 つ届ける
            let _audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });
        let frame = pipeline.next_audio().await;
        assert_eq!(
            frame.pts_us, 0,
            "音声 Object の TIMESTAMP がフレームの PTS になること"
        );
        assert_eq!(
            frame.sample_rate, 48_000,
            "catalog のサンプルレートで復号すること"
        );
        let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
        pipeline.finish().await.expect("run が正常終了すること");
        assert!(
            drain_audio(&audio_rx).is_empty(),
            "届いた音声 Object が 1 つだけであること"
        );
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

mod catalog_migration_variable_substitution_tests {
    use super::*;

    /// GOAWAY による session 移行の前後で音声が欠落せず、同じ Object が二重に流れないこと
    ///
    /// 旧 session が最後に配送した位置を、移行先の音声購読が Location Filter の
    /// Absolute Start にして取り直す (draft-ietf-moq-transport-23 §3.3.1 / §9.19.9)。
    /// 同じ位置の Object は `AudioDeliveryOrder` が重複として捨て、その次の Object が
    /// live として続く。あわせて、移行先 URL の fragment で移行先 catalog の変数置換が
    /// 適用されることを適用ログの track 名で確認する。別 origin への移行では、移行先の
    /// 音声購読に選択済みの authInfo.cat のトークンを送らず、移行先 URL の cat_tokens を使う。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_migrates_the_audio_session_without_gaps_or_duplicates() {
        run_with_timeout(async {
            let mut server1 = TestPeerServer::start()
                .await
                .expect("移行元のサーバーを起動できること");
            let mut server2 = TestPeerServer::start()
                .await
                .expect("移行先のサーバーを起動できること");
            let initial_fragment =
                "msf:moq-example--catalog&track=audio&label=hello&cat=AQID&cat=-_8";
            let migration_fragment =
                "msf:moq-example--catalog&track=audio-migrated&label=hello&cat=BAUG&cat=-_8";
            let mut run_logs = subscribe_run_logs();
            let peer2_uri = new_session_uri_with_fragment(server2.local_addr(), migration_fragment);
            let mut config = test_audio_config(server1.local_addr());
            config.url = moqt_url_with_fragment(server1.local_addr(), initial_fragment);
            let pipeline = RunningPipeline::start_with_config(config);
            // 移行を始める指示 (旧 session の音声をテストが観測してから送る)
            let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
            // 移行完了後に移行先の catalog fill fetch stream を送る指示
            let (send_catalog_tx, send_catalog_rx) = tokio::sync::oneshot::channel::<()>();
            // 移行先の peer をテストの終了まで保持する指示
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

            let peer2 = tokio::spawn(async move {
                let mut peer = server2
                    .accept()
                    .await
                    .expect("移行先の接続を受理できること");
                peer.establish()
                    .await
                    .expect("移行先で SETUP を交換できること");
                let packet = encode_opus_silence(48_000, 1);
                // catalog は FILL_PARAMETERS 付きで張り直される
                let catalog = accept_subscription_with_track_properties(
                    &mut peer,
                    21,
                    MessageParameters::new(),
                    gzip_track_properties(),
                )
                .await;
                assert!(
                    catalog.parameters.fill_parameters().is_some(),
                    "移行先の catalog 購読に FILL_PARAMETERS が載ること"
                );
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "移行先の catalog 購読は移行先 URL の cat_tokens を使うこと"
                );
                // 音声は旧 session の最後の位置から再購読される
                let audio = accept_subscription(&mut peer, 22, MessageParameters::new()).await;
                assert_eq!(
                    audio.track_name,
                    b"audio".to_vec(),
                    "移行先の再購読は選択済みの audio track を使うこと"
                );
                assert_eq!(
                    authorization_tokens(&audio.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "別 origin への移行では選択済みトークンを送らず、移行先 URL の cat_tokens を使うこと"
                );
                assert_eq!(
                    audio
                        .parameters
                        .location_filter_typed()
                        .expect("音声の LOCATION_FILTER を読めること"),
                    Some(LocationFilter::AbsoluteStart {
                        start: Location {
                            group_id: 0,
                            object_id: 0,
                        },
                    }),
                    "音声の再購読は最後に受信した位置から始めること"
                );
                // 移行中に取りこぼした同じ Object と、その次の live の Object を送る
                send_audio_subgroup_stream(&mut peer, 22, 0, 0, 0, &packet).await;
                send_audio_subgroup_stream(&mut peer, 22, 1, 0, 960, &packet).await;
                // 移行が完了してから、移行先 URL の fragment で変数置換される catalog を送る
                send_catalog_rx
                    .await
                    .expect("テストから catalog 送信の指示が届くこと");
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 1,
                            object_id: 0,
                        },
                        gzip_variable_track_name_catalog_json_with_auth_info(),
                    )],
                )
                .await;
                release_rx.await.expect("テストから終了指示が届くこと");
            });

            let peer1 = tokio::spawn(async move {
                let mut peer = server1
                    .accept()
                    .await
                    .expect("移行元の接続を受理できること");
                peer.establish()
                    .await
                    .expect("移行元で SETUP を交換できること");
                let packet = encode_opus_silence(48_000, 1);
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "移行元の catalog 購読は移行元 URL の cat_tokens を使うこと"
                );
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        variable_track_name_catalog_json_with_auth_info(),
                    )],
                )
                .await;
                let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                assert_eq!(
                    audio.track_name,
                    b"audio".to_vec(),
                    "起動時の catalog で変数置換が適用され、audio track を購読すること"
                );
                assert_eq!(
                    authorization_tokens(&audio.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "起動時の音声購読は authInfo.cat のトークンだけを載せること"
                );
                send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
                proceed_rx
                    .await
                    .expect("テストから GOAWAY の指示が届くこと");
                peer.send_goaway(peer2_uri, 5000)
                    .await
                    .expect("移行先を指す GOAWAY を送れること");
                peer.recv_close_code()
                    .await
                    .expect("旧 session の終了コードを観測できること")
            });

            let first = pipeline.next_audio().await;
            assert_eq!(first.pts_us, 0, "移行前の音声が届くこと");
            proceed_tx.send(()).expect("GOAWAY を指示できること");
            let migrated = pipeline.next_audio().await;
            assert_eq!(
                migrated.pts_us, 20_000,
                "移行中に取りこぼした音声の次の live の音声が続くこと"
            );
            send_catalog_tx
                .send(())
                .expect("移行先へ catalog を送る指示を出せること");
            wait_for_log(&mut run_logs, "tracks=[audio-migrated]").await;
            // 旧 session の close は run の移行後処理が行うため、shutdown で打ち切られる前に
            // 待つ。待ってから shutdown することで「旧 session が NO_ERROR で閉じる」ことと
            // 「移行先の音声が届く」ことを競合なく確認できる
            assert_eq!(
                tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer1)
                    .await
                    .expect("旧 session の close が上限時間内に完了すること")
                    .expect("peer1 のタスクが panic しないこと"),
                0,
                "旧 session は NO_ERROR (0) で閉じること"
            );
            let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
            pipeline.finish().await.expect("run が正常終了すること");
            assert!(
                drain_audio(&audio_rx).is_empty(),
                "同じ Object が二重に流れないこと"
            );
            release_tx.send(()).expect("peer2 を終了できること");
            peer2.await.expect("peer2 のタスクが panic しないこと");
        })
        .await;
    }

    /// request stream GOAWAY で catalog 購読を別 URL の side session へ移行し、
    /// side session の URL fragment で変数置換が適用されること
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_resolves_catalog_variables_on_the_migration_side_session() {
        run_with_timeout(async {
            let mut server1 = TestPeerServer::start()
                .await
                .expect("移行元のサーバーを起動できること");
            let mut server2 = TestPeerServer::start()
                .await
                .expect("移行先のサーバーを起動できること");
            let initial_fragment = "msf:moq-example--catalog&track=audio&label=hello";
            let side_fragment = "msf:moq-example--catalog&track=audio-side&label=hello";
            let mut run_logs = subscribe_run_logs();
            let side_uri = new_session_uri_with_fragment(server2.local_addr(), side_fragment);
            let mut config = test_audio_config(server1.local_addr());
            config.url = moqt_url_with_fragment(server1.local_addr(), initial_fragment);
            let pipeline = RunningPipeline::start_with_config(config);
            let packet = encode_opus_silence(48_000, 1);
            let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

            let peer2 = tokio::spawn(async move {
                let mut peer = server2
                    .accept()
                    .await
                    .expect("side session の接続を受理できること");
                peer.establish()
                    .await
                    .expect("side session で SETUP を交換できること");
                // catalog 購読だけを side session で再発行する
                let catalog = accept_subscription_with_track_properties(
                    &mut peer,
                    31,
                    MessageParameters::new(),
                    gzip_track_properties(),
                )
                .await;
                assert!(
                    catalog.parameters.fill_parameters().is_some(),
                    "side session の catalog 購読に FILL_PARAMETERS が載ること"
                );
                send_catalog_subgroup_stream(
                    &mut peer,
                    31,
                    &[(
                        Location {
                            group_id: 1,
                            object_id: 0,
                        },
                        gzip_variable_track_name_catalog_json(),
                    )],
                )
                .await;
                release_rx.await.expect("テストから終了指示が届くこと");
            });

            let peer1 = tokio::spawn(async move {
                let mut peer = server1
                    .accept()
                    .await
                    .expect("移行元の接続を受理できること");
                peer.establish()
                    .await
                    .expect("移行元で SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        variable_track_name_catalog_json(),
                    )],
                )
                .await;
                let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                assert_eq!(
                    audio.track_name,
                    b"audio".to_vec(),
                    "起動時の catalog で変数置換が適用され、audio track を購読すること"
                );
                send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
                proceed_rx
                    .await
                    .expect("テストから GOAWAY の指示が届くこと");
                peer.send_goaway_on_request_stream(catalog.request_id, side_uri, 5000)
                    .await
                    .expect("catalog の request stream に GOAWAY を送れること");
                peer.recv_close_code()
                    .await
                    .expect("shutdown の CONNECTION_CLOSE を観測できること")
            });

            let first = pipeline.next_audio().await;
            assert_eq!(first.pts_us, 0, "移行前の音声が届くこと");
            proceed_tx.send(()).expect("GOAWAY を指示できること");
            wait_for_log(&mut run_logs, "tracks=[audio-side]").await;
            pipeline.finish().await.expect("run が正常終了すること");
            release_tx.send(()).expect("side session を終了できること");
            peer2.await.expect("peer2 のタスクが panic しないこと");
            assert_eq!(
                peer1.await.expect("peer1 のタスクが panic しないこと"),
                0,
                "shutdown は NO_ERROR (0) で接続を閉じること"
            );
        })
        .await;
    }

    /// catalog の request stream を side session へ移行したとき、MSF_COMPRESSION が
    /// 未サポートなら catalog の payload を処理せず、移行を失敗させること
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_rejects_an_unsupported_catalog_compression_on_the_migration_side_session() {
        run_with_timeout(async {
        let mut server1 = TestPeerServer::start()
            .await
            .expect("移行元のサーバーを起動できること");
        let mut server2 = TestPeerServer::start()
            .await
            .expect("移行先のサーバーを起動できること");
        let initial_fragment = "msf:moq-example--catalog&track=audio&label=hello";
        let side_fragment = "msf:moq-example--catalog&track=audio-side&label=hello";
        let mut run_logs = subscribe_run_logs();
        let side_uri = new_session_uri_with_fragment(server2.local_addr(), side_fragment);
        let mut config = test_audio_config(server1.local_addr());
        config.url = moqt_url_with_fragment(server1.local_addr(), initial_fragment);
        let pipeline = RunningPipeline::start_with_config(config);
        let packet = encode_opus_silence(48_000, 1);
        let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
        let (release1_tx, release1_rx) = tokio::sync::oneshot::channel::<()>();
        let (release2_tx, release2_rx) = tokio::sync::oneshot::channel::<()>();

        let peer2 = tokio::spawn(async move {
            let mut peer = server2
                .accept()
                .await
                .expect("side session の接続を受理できること");
            peer.establish()
                .await
                .expect("side session で SETUP を交換できること");
            let catalog = accept_subscription_with_track_properties(
                &mut peer,
                31,
                MessageParameters::new(),
                unsupported_track_properties(),
            )
            .await;
            assert!(
                catalog.parameters.fill_parameters().is_some(),
                "side session の catalog 購読に FILL_PARAMETERS が載ること"
            );
            release2_rx.await.expect("テストから終了指示が届くこと");
        });

        let peer1 = tokio::spawn(async move {
            let mut peer = server1
                .accept()
                .await
                .expect("移行元の接続を受理できること");
            peer.establish()
                .await
                .expect("移行元で SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    variable_track_name_catalog_json(),
                )],
            )
            .await;
            let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            assert_eq!(
                audio.track_name,
                b"audio".to_vec(),
                "起動時の catalog で変数置換が適用され、audio track を購読すること"
            );
            send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
            proceed_rx
                .await
                .expect("テストから GOAWAY の指示が届くこと");
            peer.send_goaway_on_request_stream(catalog.request_id, side_uri, 5000)
                .await
                .expect("catalog の request stream に GOAWAY を送れること");
            release1_rx.await.expect("テストから終了指示が届くこと");
        });

        let first = pipeline.next_audio().await;
        assert_eq!(first.pts_us, 0, "移行前の音声が届くこと");
        proceed_tx.send(()).expect("GOAWAY を指示できること");
        wait_for_log(
            &mut run_logs,
            "failed to read MSF_COMPRESSION for the re-issued catalog subscription on the side session",
        )
        .await;
        release1_tx.send(()).expect("移行元の peer を終了できること");
        release2_tx.send(()).expect("side session の peer を終了できること");
        tokio::time::timeout(Duration::from_secs(10), peer1)
            .await
            .expect("移行元の peer が終了すること")
            .expect("peer1 のタスクが panic しないこと");
        tokio::time::timeout(Duration::from_secs(10), peer2)
            .await
            .expect("side session の peer が終了すること")
            .expect("peer2 のタスクが panic しないこと");
        let run_result = tokio::time::timeout(FINISH_TIMEOUT, pipeline.handle)
            .await
            .expect("run が終了すること")
            .expect("run のタスクが panic しないこと");
        let _ = run_result;
    })
    .await;
    }

    /// 同一 session で catalog の request stream を再発行したとき、SUBSCRIBE_OK の
    /// MSF_COMPRESSION を反映して gzip catalog を展開し、変数置換を適用すること
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_reissues_the_catalog_request_stream_with_gzip_catalog() {
        run_with_timeout(async {
            let mut server = TestPeerServer::start()
                .await
                .expect("テスト用サーバーを起動できること");
            let fragment =
                "msf:moq-example--catalog&track=audio&label=hello&reissued=audio-reissued";
            let mut run_logs = subscribe_run_logs();
            let mut config = test_audio_config(server.local_addr());
            config.url = moqt_url_with_fragment(server.local_addr(), fragment);
            let pipeline = RunningPipeline::start_with_config(config);
            let packet = encode_opus_silence(48_000, 1);
            let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

            let peer = tokio::spawn(async move {
                let mut peer = server
                    .accept()
                    .await
                    .expect("client の接続を受理できること");
                peer.establish().await.expect("SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        variable_track_name_catalog_json(),
                    )],
                )
                .await;
                let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                assert_eq!(
                    audio.track_name,
                    b"audio".to_vec(),
                    "起動時の catalog で変数置換が適用され、audio track を購読すること"
                );
                send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
                proceed_rx
                    .await
                    .expect("テストから GOAWAY の指示が届くこと");
                peer.send_goaway_on_request_stream(catalog.request_id, Vec::new(), 5000)
                    .await
                    .expect("catalog の request stream に GOAWAY を送れること");
                let reissued = accept_subscription_with_track_properties(
                    &mut peer,
                    21,
                    MessageParameters::new(),
                    gzip_track_properties(),
                )
                .await;
                assert!(
                    reissued.parameters.fill_parameters().is_some(),
                    "再発行した catalog 購読に FILL_PARAMETERS が載ること"
                );
                send_catalog_subgroup_stream(
                    &mut peer,
                    21,
                    &[(
                        Location {
                            group_id: 1,
                            object_id: 0,
                        },
                        gzip_catalog_json(&variable_track_name_catalog_json_with("reissued")),
                    )],
                )
                .await;
                release_rx.await.expect("テストから終了指示が届くこと");
            });

            let first = pipeline.next_audio().await;
            assert_eq!(first.pts_us, 0, "移行前の音声が届くこと");
            proceed_tx.send(()).expect("GOAWAY を指示できること");
            wait_for_log(
                &mut run_logs,
                "Applied MSF catalog (group=1, object=0): tracks=[audio-reissued]",
            )
            .await;
            pipeline.finish().await.expect("run が正常終了すること");
            release_tx.send(()).expect("peer を終了できること");
            peer.await.expect("peer のタスクが panic しないこと");
        })
        .await;
    }

    /// 同一 session で catalog を再発行したとき、MSF_COMPRESSION が未サポートなら
    /// catalog の payload を処理せず、session をエラーで終了すること
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_rejects_an_unsupported_catalog_compression_on_request_reissue() {
        run_with_timeout(async {
            let mut server = TestPeerServer::start()
                .await
                .expect("テスト用サーバーを起動できること");
            let fragment = "msf:moq-example--catalog&track=audio&label=hello";
            let mut config = test_audio_config(server.local_addr());
            config.url = moqt_url_with_fragment(server.local_addr(), fragment);
            let pipeline = RunningPipeline::start_with_config(config);
            let packet = encode_opus_silence(48_000, 1);
            let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();

            let peer = tokio::spawn(async move {
                let mut peer = server
                    .accept()
                    .await
                    .expect("client の接続を受理できること");
                peer.establish().await.expect("SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        variable_track_name_catalog_json(),
                    )],
                )
                .await;
                let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                assert_eq!(
                    audio.track_name,
                    b"audio".to_vec(),
                    "起動時の catalog で変数置換が適用され、audio track を購読すること"
                );
                send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
                proceed_rx
                    .await
                    .expect("テストから GOAWAY の指示が届くこと");
                peer.send_goaway_on_request_stream(catalog.request_id, Vec::new(), 5000)
                    .await
                    .expect("catalog の request stream に GOAWAY を送れること");
                let reissued = accept_subscription_with_track_properties(
                    &mut peer,
                    21,
                    MessageParameters::new(),
                    unsupported_track_properties(),
                )
                .await;
                assert!(
                    reissued.parameters.fill_parameters().is_some(),
                    "再発行した catalog 購読に FILL_PARAMETERS が載ること"
                );
                peer.recv_close_code()
                    .await
                    .expect("未サポートの圧縮方式で session が閉じることを観測できること")
            });

            let first = pipeline.next_audio().await;
            assert_eq!(first.pts_us, 0, "移行前の音声が届くこと");
            proceed_tx.send(()).expect("GOAWAY を指示できること");
            let close_code = peer.await.expect("peer のタスクが panic しないこと");
            assert_ne!(
                close_code, 0,
                "未サポートの catalog 圧縮方式では PROTOCOL_VIOLATION で session を閉じること"
            );
            let run_result = tokio::time::timeout(FINISH_TIMEOUT, pipeline.handle)
                .await
                .expect("run が終了すること")
                .expect("run のタスクが panic しないこと");
            assert!(
                run_result.is_err(),
                "未サポートの catalog 圧縮方式では run がエラー終了すること"
            );
        })
        .await;
    }
    /// 移行先の catalog 購読で未サポートの MSF_COMPRESSION を受けたら移行を失敗させること
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resubscribe_tracks_rejects_an_unsupported_catalog_compression() {
        run_with_timeout(async {
            let (mut peer, mut client, _acceptor) = connect_pair().await;
            let plan = ResubscribePlan {
                catalog_namespace: Some(test_track_namespace()),
                video: None,
                audio: None,
                sap_timeline: None,
                rendezvous_timeout_ms: 10_000,
            };
            let last_locations = LastReceivedLocations::default();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let peer_task = tokio::spawn(async move {
                let catalog = accept_subscription_with_track_properties(
                    &mut peer,
                    7,
                    MessageParameters::new(),
                    unsupported_track_properties(),
                )
                .await;
                assert!(
                    catalog.parameters.fill_parameters().is_some(),
                    "catalog の再購読に FILL_PARAMETERS が載ること"
                );
                release_rx.await.expect("テストから終了指示が届くこと");
            });
            let result = resubscribe_tracks(&mut client, &plan, &last_locations).await;
            release_tx.send(()).expect("peer を終了できること");
            peer_task.await.expect("peer のタスクが panic しないこと");
            assert!(
                matches!(
                    result,
                    Err(Error::Moqt(MessageError::UnsupportedCompression(2)))
                ),
                "未サポートの catalog 圧縮方式では移行先の再購読が失敗すること"
            );
        })
        .await;
    }
}

/// request stream 単位の再発行の前後で音声が連続すること
///
/// request stream 上の GOAWAY を受けた moq-sub は、旧購読に STOP_SENDING を送ってから
/// 同じ session に再購読する (`reissue_request`。draft-ietf-moq-transport-23 §9.2 /
/// §6.4.2.3)。再購読は最後に受信した位置から始まり、同じ Object は重複として捨てられ、
/// 次の Object が続く。再購読には選択済みの認可トークンを使い、URL の cat_tokens を
/// 自動付与しない。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_reissues_the_audio_request_stream_without_gaps() {
    run_with_timeout(async {
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let fragment = "msf:moq-example--catalog&cat=AQID&cat=-_8";
        let mut config = test_audio_config(server.local_addr());
        config.url = moqt_url_with_fragment(server.local_addr(), fragment);
        let pipeline = RunningPipeline::start_with_config(config);
        let packet = encode_opus_silence(48_000, 1);
        let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let mut peer = server
                .accept()
                .await
                .expect("client の接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            assert_eq!(
                authorization_tokens(&catalog.parameters),
                vec![
                    AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                    AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                ],
                "catalog 購読は URL の cat_tokens を使うこと"
            );
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    audio_catalog_json_with_auth_info(),
                )],
            )
            .await;
            let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            assert_eq!(
                authorization_tokens(&audio.parameters),
                vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                "音声の SUBSCRIBE は authInfo.cat のトークンだけを載せること"
            );
            send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
            proceed_rx.await.expect("テストから再発行の指示が届くこと");
            // 音声の request stream に GOAWAY を送り、request 単位移行を起こす
            peer.send_goaway_on_request_stream(audio.request_id, Vec::new(), 5000)
                .await
                .expect("request stream に GOAWAY を送れること");
            // 旧購読は STOP_SENDING で終端される
            let ended = tokio::time::timeout(
                EVENT_WAIT_TIMEOUT,
                peer.recv_request_stream_message(audio.request_id),
            )
            .await
            .expect("旧音声 request stream が上限時間内に終端されること");
            match ended {
                Ok(RequestStreamRead::Closed(RequestStreamEnd::Reset { error_code, .. })) => {
                    assert_eq!(
                        error_code,
                        Some(STREAM_CANCELLED),
                        "STOP_SENDING は CANCELLED で終端すること"
                    );
                }
                Ok(other) => {
                    panic!("旧音声 request stream が RESET で終端されること: {other:?}")
                }
                Err(error) => {
                    panic!("旧音声 request stream を読めること: {error}")
                }
            }
            // 同じ session に最後の位置から再購読される
            let reissued = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            assert_eq!(
                authorization_tokens(&reissued.parameters),
                vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                "再発行した音声の SUBSCRIBE も選択済みのトークンを使うこと"
            );
            assert!(
                reissued.parameters.fill_parameters().is_none(),
                "音声の再購読に FILL_PARAMETERS を載せないこと"
            );
            assert_eq!(
                reissued
                    .parameters
                    .location_filter_typed()
                    .expect("音声の LOCATION_FILTER を読めること"),
                Some(LocationFilter::AbsoluteStart {
                    start: Location {
                        group_id: 0,
                        object_id: 0,
                    },
                }),
                "音声の再購読は最後に受信した位置から始めること"
            );
            // 境界の位置の Object と、その次の Object を送る
            send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
            send_audio_subgroup_stream(&mut peer, 9, 1, 0, 960, &packet).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });
        let first = pipeline.next_audio().await;
        assert_eq!(first.pts_us, 0, "再発行前の音声が届くこと");
        proceed_tx.send(()).expect("再発行を指示できること");
        let reissued = pipeline.next_audio().await;
        assert_eq!(
            reissued.pts_us, 20_000,
            "再発行の境界の次の音声が続くこと (同じ Object は二重に流れない)"
        );
        let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
        pipeline.finish().await.expect("run が正常終了すること");
        assert!(
            drain_audio(&audio_rx).is_empty(),
            "同じ Object が二重に流れないこと"
        );
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// FETCH の request stream GOAWAY で同じ FETCH が移行先の session に再発行されること
///
/// request 単位の移行先が別 URL の場合、moq-sub は専用の side session を確立し、
/// 元の FETCH と同じ namespace / track name / メッセージパラメータで発行し直す
/// (draft-ietf-moq-transport-23 §9.2 (GOAWAY) の "re-issue that specific request on a
/// session at the specified URI")。別 origin の side session では選択済みの
/// `authInfo.cat` トークンを送らず、移行先 URL の `cat_tokens` を使う。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_reissues_a_fetch_on_the_migration_side_session() {
    run_with_timeout(async {
        let mut server1 = TestPeerServer::start()
            .await
            .expect("移行元のサーバーを起動できること");
        let mut server2 = TestPeerServer::start()
            .await
            .expect("移行先のサーバーを起動できること");
        let initial_fragment = "msf:moq-example--catalog&cat=AQID&cat=-_8";
        let migration_fragment = "msf:moq-example--catalog&cat=BAUG&cat=-_8";
        let peer2_uri = new_session_uri_with_fragment(server2.local_addr(), migration_fragment);
        let mut config = test_audio_config(server1.local_addr());
        config.url = moqt_url_with_fragment(server1.local_addr(), initial_fragment);
        let pipeline = RunningPipeline::start_with_config(config);
        let (old_stream_ended_tx, old_stream_ended_rx) = tokio::sync::oneshot::channel::<()>();

        let peer2 = tokio::spawn(async move {
            let mut peer = server2
                .accept()
                .await
                .expect("移行先の接続を受理できること");
            peer.establish()
                .await
                .expect("移行先で SETUP を交換できること");
            peer.recv_request_start()
                .await
                .expect("移行先で FETCH を受理できること")
        });
        let peer1 = tokio::spawn(async move {
            let mut peer = server1
                .accept()
                .await
                .expect("移行元の接続を受理できること");
            peer.establish()
                .await
                .expect("移行元で SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json_with_auth_info(),
                )],
            )
            .await;
            // SUBSCRIBE_OK の LARGEST_OBJECT で映像の FETCH を発行させる
            let mut video_ok_parameters = MessageParameters::new();
            video_ok_parameters.set_largest_object(2, 0);
            let video = accept_subscription(&mut peer, 8, video_ok_parameters).await;
            assert_eq!(
                authorization_tokens(&video.parameters),
                vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                "移行元の映像購読は authInfo.cat のトークンだけを載せること"
            );
            // publisher が Object を publish 済みでない track への FETCH は
            // INVALID_RANGE で拒否されるため、FETCH を受理させる前に publish 済みの
            // Location を記録する
            peer.note_published_object(video.request_id, 2, 0)
                .expect("映像の publish 済み Location を記録できること");
            // 映像の REQUEST_UPDATE を読み捨てたあと、FETCH を受理する
            let _update = peer
                .recv_request_stream_message(video.request_id)
                .await
                .expect("映像の REQUEST_UPDATE を読めること");
            let message = peer
                .recv_request_start()
                .await
                .expect("映像の FETCH を受理できること");
            let ControlMessage::Fetch(fetch) = message else {
                panic!("FETCH が request stream の先頭に届くこと: {message:?}");
            };
            let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            assert!(
                authorization_tokens(&audio.parameters).is_empty(),
                "authInfo が無い音声 track の SUBSCRIBE には認可トークンを付けないこと"
            );
            // FETCH の request stream に別 URL を指す GOAWAY を送る
            peer.send_goaway_on_request_stream(fetch.request_id, peer2_uri, 5000)
                .await
                .expect("FETCH の request stream に GOAWAY を送れること");
            // 移行に成功すると main ループが旧 FETCH request stream を
            // STOP_SENDING で終端する (stop_fetch_request_stream)
            let ended = tokio::time::timeout(
                EVENT_WAIT_TIMEOUT,
                peer.recv_request_stream_message(fetch.request_id),
            )
            .await
            .expect("旧 FETCH request stream が上限時間内に終端されること");
            match ended {
                Ok(RequestStreamRead::Closed(RequestStreamEnd::Reset { error_code, .. })) => {
                    assert_eq!(
                        error_code,
                        Some(STREAM_CANCELLED),
                        "旧 request stream は CANCELLED で終端されること"
                    );
                }
                Ok(other) => {
                    panic!("旧 FETCH request stream が RESET で終端されること: {other:?}")
                }
                Err(error) => panic!("旧 FETCH request stream を読めること: {error}"),
            }
            old_stream_ended_tx
                .send(())
                .expect("旧 FETCH request stream の終端をテストへ通知できること");
            let code = peer
                .recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること");
            (ControlMessage::Fetch(fetch), code)
        });

        // 移行先の side session が FETCH を受理するまで待つ
        let migrated = tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer2)
            .await
            .expect("上限時間内に移行先の session を確立できること")
            .expect("peer2 のタスクが panic しないこと");
        // 移行元が旧 request stream の終端を観測してから shutdown する。移行の成功と
        // 旧 request stream の終端は main ループの中で前後し得るため、先に shutdown すると
        // 旧 request stream が RESET ではなく接続の終了 (CONNECTION_CLOSE) で閉じ、
        // 移行元が終端の種類を観測できない
        tokio::time::timeout(EVENT_WAIT_TIMEOUT, old_stream_ended_rx)
            .await
            .expect("移行元が旧 FETCH request stream の終端を上限時間内に観測すること")
            .expect("移行元のタスクが旧 FETCH request stream の終端を通知すること");
        let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
        pipeline.finish().await.expect("run が正常終了すること");
        assert!(
            drain_audio(&audio_rx).is_empty(),
            "音声 Object は届いていないこと"
        );
        let (original, code) = peer1.await.expect("peer1 のタスクが panic しないこと");
        assert_eq!(code, 0, "shutdown は NO_ERROR (0) で接続を閉じること");
        let ControlMessage::Fetch(original) = original else {
            panic!("移行元でも FETCH が受理されていること");
        };
        let ControlMessage::Fetch(migrated) = migrated else {
            panic!("移行先でも FETCH が受理されていること");
        };
        assert_eq!(
            migrated.track_namespace, original.track_namespace,
            "移行先の FETCH が同じ namespace を指すこと"
        );
        assert_eq!(
            migrated.track_name, original.track_name,
            "移行先の FETCH が同じ track name を指すこと"
        );
        let original_parameters: Vec<_> = original
            .parameters
            .as_slice()
            .iter()
            .filter(|parameter| {
                parameter.param_type != shiguredo_moqt::message_parameter::PARAM_AUTHORIZATION_TOKEN
            })
            .cloned()
            .collect();
        let migrated_parameters: Vec<_> = migrated
            .parameters
            .as_slice()
            .iter()
            .filter(|parameter| {
                parameter.param_type != shiguredo_moqt::message_parameter::PARAM_AUTHORIZATION_TOKEN
            })
            .cloned()
            .collect();
        assert_eq!(
            migrated_parameters, original_parameters,
            "移行先の FETCH が同じメッセージパラメータ (要求 range) を持つこと"
        );
        assert_eq!(
            authorization_tokens(&original.parameters),
            vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
            "移行元の FETCH は選択済みの authInfo.cat トークンを使うこと"
        );
        assert_eq!(
            authorization_tokens(&migrated.parameters),
            vec![
                AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
            ],
            "別 origin の side session の FETCH は選択済みトークンを送らず、移行先 URL の cat_tokens を使うこと"
        );
    })
    .await;
}

/// FETCH の移行に失敗した場合は警告して購読を続け、main ループを終了しないこと
///
/// 移行先が MOQT の ALPN を広告しないため接続できない場合を再現する。FETCH は
/// 欠落した Group を補う補助であり、移行の失敗で live の購読を止めない。移行失敗の
/// 観測には、警告ログ (文言は run の契約として固定する)、旧 FETCH の RESET 終端、
/// その後に届く音声 Object の受信を使う。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_continues_the_subscription_after_a_failed_fetch_migration() {
    run_with_timeout(async {
        // 警告ログを待つため、pipeline の起動前に購読を設定する
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("移行元のサーバーを起動できること");
        // ALPN を広告しないサーバーは client のハンドシェイクを失敗させる。
        // 接続を受理する必要はない (server の background driver がハンドシェイクを
        // 進め、client 側の ALPN 検証が失敗する)。accept を待つと ALPN 不一致が
        // server の accept エラーとして返らずテストが止まるため、待たない
        let failing_server = TestPeerServer::start_with_alpn(&[])
            .await
            .expect("ALPN を広告しないサーバーを起動できること");
        let failing_uri = new_session_uri(failing_server.local_addr());
        let pipeline = RunningPipeline::start(server.local_addr());
        let packet = encode_opus_silence(48_000, 1);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("移行元の接続を受理できること");
            peer.establish()
                .await
                .expect("移行元で SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(640, 480),
                )],
            )
            .await;
            let mut video_ok_parameters = MessageParameters::new();
            video_ok_parameters.set_largest_object(2, 0);
            let video = accept_subscription(&mut peer, 8, video_ok_parameters).await;
            // publisher が Object を publish 済みでない track への FETCH は
            // INVALID_RANGE で拒否されるため、FETCH を受理させる前に publish 済みの
            // Location を記録する
            peer.note_published_object(video.request_id, 2, 0)
                .expect("映像の publish 済み Location を記録できること");
            let _update = peer
                .recv_request_stream_message(video.request_id)
                .await
                .expect("映像の REQUEST_UPDATE を読めること");
            let message = peer
                .recv_request_start()
                .await
                .expect("映像の FETCH を受理できること");
            let ControlMessage::Fetch(fetch) = message else {
                panic!("FETCH が request stream の先頭に届くこと: {message:?}");
            };
            let _audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            // 移行先は接続できない。期限切れを短くして失敗を確定させる
            peer.send_goaway_on_request_stream(fetch.request_id, failing_uri, 500)
                .await
                .expect("FETCH の request stream に GOAWAY を送れること");
            let ended = tokio::time::timeout(
                EVENT_WAIT_TIMEOUT,
                peer.recv_request_stream_message(fetch.request_id),
            )
            .await
            .expect("FETCH の移行失敗後に旧 request stream が終端されること");
            match ended {
                Ok(RequestStreamRead::Closed(RequestStreamEnd::Reset { error_code, .. })) => {
                    assert_eq!(
                        error_code,
                        Some(STREAM_CANCELLED),
                        "旧 request stream は CANCELLED で終端されること"
                    );
                }
                Ok(other) => {
                    panic!("旧 FETCH request stream が RESET で終端されること: {other:?}")
                }
                Err(error) => panic!("旧 FETCH request stream を読めること: {error}"),
            }
            // 購読は続くため、音声 Object を届けて受信できる
            send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        // FETCH の移行失敗は警告ログで観測できる。警告文言は run の内部状態の
        // 契約として固定する
        wait_for_log(&mut run_logs, "Failed to migrate the FETCH request").await;
        let frame = pipeline.next_audio().await;
        assert_eq!(
            frame.pts_us, 0,
            "FETCH の移行に失敗しても音声の購読が続くこと"
        );
        let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
        pipeline.finish().await.expect("run が正常終了すること");
        assert!(
            drain_audio(&audio_rx).is_empty(),
            "届いた音声 Object が 1 つだけであること"
        );
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// 別 URL の side session へ音声の request を移行した後、音声 Object が音声チャネルへ
/// 1 度だけ流れること
///
/// request stream 単位の移行では、移行先の side session が音声だけを購読し直し
/// (draft-ietf-moq-transport-23 §9.2)、`AudioDeliveryOrder` が境界の位置の Object
/// (再送) を重複として捨てる。再送と次の Object は同じ subgroup stream に載せ、
/// Object の到着順に依存せず重複判定を検証する。メイン session は shutdown まで
/// 維持され、NO_ERROR (0) で閉じる。
/// 別 origin の side session では、音声の再購読に選択済みトークンを送らず、移行先 URL の
/// cat_tokens を使う。
///
/// このテストが観測するのは、side session の音声だけが音声チャネルへ 1 度ずつ届くことと、
/// メイン session が shutdown で NO_ERROR (0) で閉じることである。メイン session の
/// 受信継続そのものは別の test (session 移行) が観測する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_migrates_the_audio_request_to_a_side_session_without_duplicates() {
    run_with_timeout(async {
        let mut server1 = TestPeerServer::start()
            .await
            .expect("移行元のサーバーを起動できること");
        let mut server2 = TestPeerServer::start()
            .await
            .expect("移行先のサーバーを起動できること");
        let initial_fragment = "msf:moq-example--catalog&cat=AQID&cat=-_8";
        let migration_fragment = "msf:moq-example--catalog&cat=BAUG&cat=-_8";
        let peer2_uri = new_session_uri_with_fragment(server2.local_addr(), migration_fragment);
        let mut config = test_audio_config(server1.local_addr());
        config.url = moqt_url_with_fragment(server1.local_addr(), initial_fragment);
        let pipeline = RunningPipeline::start_with_config(config);
        let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (old_stream_ended_tx, old_stream_ended_rx) = tokio::sync::oneshot::channel::<()>();

        let peer2 = tokio::spawn(async move {
            let mut peer = server2
                .accept()
                .await
                .expect("移行先の接続を受理できること");
            peer.establish()
                .await
                .expect("移行先で SETUP を交換できること");
            let packet = encode_opus_silence(48_000, 1);
            // 音声の購読だけが移行する
            let audio = accept_subscription(&mut peer, 29, MessageParameters::new()).await;
            assert_eq!(
                authorization_tokens(&audio.parameters),
                vec![
                    AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                    AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                ],
                "別 origin の side session では選択済みトークンを送らず、移行先 URL の cat_tokens を使うこと"
            );
            assert!(
                audio.parameters.fill_parameters().is_none(),
                "音声の再購読に FILL_PARAMETERS を載せないこと"
            );
            assert_eq!(
                audio
                    .parameters
                    .location_filter_typed()
                    .expect("音声の LOCATION_FILTER を読めること"),
                Some(LocationFilter::AbsoluteStart {
                    start: Location {
                        group_id: 0,
                        object_id: 0,
                    },
                }),
                "音声の再購読は最後に受信した位置から始めること"
            );
            // 境界の位置の Object (0,0) の再送と、その次の Object (0,1) を 1 本の
            // subgroup stream に載せる。Object の到着順を固定し、重複判定を
            // 無効化する退行 (再送が音声チャネルへ流れる) を確実に検出するためである
            send_audio_subgroup_objects(
                &mut peer,
                29,
                0,
                &[(0, 0, packet.clone()), (1, 960, packet)],
            )
            .await;
            release_rx.await.expect("テストから終了指示が届くこと");
        });

        let peer1 = tokio::spawn(async move {
            let mut peer = server1
                .accept()
                .await
                .expect("移行元の接続を受理できること");
            peer.establish()
                .await
                .expect("移行元で SETUP を交換できること");
            let packet = encode_opus_silence(48_000, 1);
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            assert_eq!(
                authorization_tokens(&catalog.parameters),
                vec![
                    AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                    AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                ],
                "移行元の catalog 購読は移行元 URL の cat_tokens を使うこと"
            );
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    audio_catalog_json_with_auth_info(),
                )],
            )
            .await;
            let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            assert_eq!(
                authorization_tokens(&audio.parameters),
                vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                "移行元の音声購読は authInfo.cat のトークンだけを載せること"
            );
            send_audio_subgroup_stream(&mut peer, 9, 0, 0, 0, &packet).await;
            proceed_rx.await.expect("テストから移行の指示が届くこと");
            peer.send_goaway_on_request_stream(audio.request_id, peer2_uri, 5000)
                .await
                .expect("音声の request stream に GOAWAY を送れること");
            let ended = tokio::time::timeout(
                EVENT_WAIT_TIMEOUT,
                peer.recv_request_stream_message(audio.request_id),
            )
            .await
            .expect("旧音声 request stream が上限時間内に終端されること");
            match ended {
                Ok(RequestStreamRead::Closed(RequestStreamEnd::Reset { error_code, .. })) => {
                    assert_eq!(
                        error_code,
                        Some(STREAM_CANCELLED),
                        "旧 request stream は CANCELLED で終端されること"
                    );
                }
                Ok(other) => {
                    panic!("旧音声 request stream が RESET で終端されること: {other:?}")
                }
                Err(error) => panic!("旧音声 request stream を読めること: {error}"),
            }
            old_stream_ended_tx
                .send(())
                .expect("旧音声 request stream の終端をテストへ通知できること");
            peer.recv_close_code()
                .await
                .expect("メイン session の終了コードを観測できること")
        });

        let first = pipeline.next_audio().await;
        assert_eq!(first.pts_us, 0, "移行前の音声が届くこと");
        proceed_tx.send(()).expect("移行を指示できること");
        let migrated = pipeline.next_audio().await;
        assert_eq!(
            migrated.pts_us, 20_000,
            "side session の音声が音声チャネルへ 1 度だけ流れること"
        );
        // 移行元が旧 request stream の終端を観測してから shutdown する。移行の成功と
        // 旧 request stream の終端は main ループの中で前後し得るため、先に shutdown すると
        // 旧 request stream が RESET ではなく接続の終了 (CONNECTION_CLOSE) で閉じ、
        // 移行元が終端の種類を観測できない
        tokio::time::timeout(EVENT_WAIT_TIMEOUT, old_stream_ended_rx)
            .await
            .expect("移行元が旧音声 request stream の終端を上限時間内に観測すること")
            .expect("移行元のタスクが旧音声 request stream の終端を通知すること");
        let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
        pipeline.finish().await.expect("run が正常終了すること");
        assert!(
            drain_audio(&audio_rx).is_empty(),
            "同じ Object が二重に流れないこと"
        );
        assert_eq!(
            peer1.await.expect("peer1 のタスクが panic しないこと"),
            0,
            "メイン session は NO_ERROR (0) で閉じること"
        );
        release_tx.send(()).expect("peer2 を終了できること");
        peer2.await.expect("peer2 のタスクが panic しないこと");
    })
    .await;
}

/// 移行先の catalog / audio の PUBLISH_DONE (TRACK_ENDED) 後も video の受信が続くこと
///
/// GOAWAY で別サーバーの session へ移行し、移行先が catalog と audio の SUBSCRIBE に
/// PUBLISH_DONE(TRACK_ENDED) を送る (video には送らない)。PUBLISH_DONE は subscription
/// 単位の終端であり (draft-ietf-moq-transport-23 §9.9)、catalog / audio の終了だけでは
/// 全 media track が終了したことにならないため pipeline を終えない。その後も video の
/// Object が復号されて frame_tx へ届くことを確認する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_continues_video_after_audio_publish_done_on_the_migration_destination() {
    run_with_timeout(async {
        let mut server1 = TestPeerServer::start()
            .await
            .expect("移行元のサーバーを起動できること");
        let mut server2 = TestPeerServer::start()
            .await
            .expect("移行先のサーバーを起動できること");
        let peer2_uri = new_session_uri(server2.local_addr());
        // audio の永続終了が tick で処理されたことをログで観測し、その後に video の
        // Object を送る。PUBLISH_DONE の処理と video stream の到着順に依存せず、
        // 「PUBLISH_DONE の後も pipeline が生きている」ことを確かめるためである
        let mut run_logs = subscribe_run_logs();
        let (video_tx, video_rx) = tokio::sync::oneshot::channel::<()>();
        let pipeline = RunningPipeline::start(server1.local_addr());
        let keyframe = encode_vp8_keyframe(64, 48);

        let peer2 = tokio::spawn(async move {
            let mut peer = server2
                .accept()
                .await
                .expect("移行先の接続を受理できること");
            peer.establish()
                .await
                .expect("移行先で SETUP を交換できること");
            // 移行先での張り直しは catalog → 映像 → 音声の順である
            let catalog = accept_subscription(&mut peer, 21, MessageParameters::new()).await;
            assert!(
                catalog.parameters.fill_parameters().is_some(),
                "移行先の catalog 購読に FILL_PARAMETERS が載ること"
            );
            // catalog の購読だけを PUBLISH_DONE(TRACK_ENDED) で終端しても
            // video / audio の購読は止まらない
            peer.send_publish_done(catalog.request_id, PUBLISH_DONE_TRACK_ENDED, 0)
                .await
                .expect("catalog の PUBLISH_DONE を送れること");
            let _video = accept_subscription(&mut peer, 22, MessageParameters::new()).await;
            let audio = accept_subscription(&mut peer, 23, MessageParameters::new()).await;
            // audio の購読だけを PUBLISH_DONE(TRACK_ENDED) で終端する
            peer.send_publish_done(audio.request_id, PUBLISH_DONE_TRACK_ENDED, 0)
                .await
                .expect("audio の PUBLISH_DONE を送れること");
            // audio の終了が処理されたことをテストがログで観測してから、video の
            // Object を届ける
            video_rx
                .await
                .expect("テストから映像 Object 送信の指示が届くこと");
            send_video_subgroup_stream(&mut peer, 22, 0, 0, 0, &keyframe).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        let peer1 = tokio::spawn(async move {
            let mut peer = server1
                .accept()
                .await
                .expect("移行元の接続を受理できること");
            peer.establish()
                .await
                .expect("移行元で SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(64, 48),
                )],
            )
            .await;
            let _video = accept_subscription(&mut peer, 8, MessageParameters::new()).await;
            let _audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            peer.send_goaway(peer2_uri, 5000)
                .await
                .expect("移行先を指す GOAWAY を送れること");
            peer.recv_close_code()
                .await
                .expect("旧 session の終了コードを観測できること")
        });

        // audio の永続終了が処理されたことを待つ。ログメッセージは run の内部状態の
        // 契約として固定する
        wait_for_log(
            &mut run_logs,
            "Track ended permanently by PUBLISH_DONE: kind=Audio",
        )
        .await;
        video_tx
            .send(())
            .expect("映像 Object の送信を指示できること");

        // audio の PUBLISH_DONE の後に届いた video Object が復号されて frame_tx へ
        // 流れること。run が audio の終了だけで止まっていればフレームは届かない
        let frame = pipeline.next_video().await;
        assert_eq!(frame.width, 64, "catalog の解像度で映像が復号されること");
        assert_eq!(frame.height, 48, "catalog の解像度で映像が復号されること");
        assert_eq!(
            frame.timestamp_us,
            Some(0),
            "映像 Object の TIMESTAMP がフレームの PTS になること"
        );
        // 旧 session の close は run の移行後処理が行うため、shutdown で打ち切られる前に
        // 待つ
        assert_eq!(
            tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer1)
                .await
                .expect("旧 session の close が上限時間内に完了すること")
                .expect("peer1 のタスクが panic しないこと"),
            0,
            "旧 session は NO_ERROR (0) で閉じること"
        );
        pipeline
            .finish()
            .await
            .expect("catalog / audio の PUBLISH_DONE 後も run が正常終了すること");
        assert_eq!(
            peer2.await.expect("peer2 のタスクが panic しないこと"),
            0,
            "移行先の session は NO_ERROR (0) で閉じること"
        );
    })
    .await;
}

/// Session が自動拒否した request を `recv_request_start` が Err として返すこと
///
/// publisher が Object を publish していない track への FETCH は Session が
/// REQUEST_ERROR (INVALID_RANGE) を積み、`Session::recv_request` 自体は Ok を返す
/// (自動拒否)。拒否された request は Session が応答を送るため、テスト側が応答しては
/// ならない。ハーネスは Session の追跡表を見て自動拒否を Err として報告する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recv_request_start_reports_an_automatically_rejected_request() {
    run_with_timeout(async {
        let (mut peer, mut client, _acceptor) = connect_pair().await;
        // publisher 役の subscription を作る。Object は publish しない
        let _video = subscribe_with_peer(
            &mut client,
            &mut peer,
            &SubscribeTarget {
                namespace: test_track_namespace(),
                track_name: b"video".to_vec(),
                auth_tokens: SubscribeAuthTokens::UrlTokens,
            },
            video_subscribe_parameters(None),
            8,
            MessageParameters::new(),
        )
        .await;
        client
            .fetch(
                test_track_namespace(),
                b"video".to_vec(),
                fetch_range_parameters(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    Location {
                        group_id: 2,
                        object_id: 0,
                    },
                ),
            )
            .await
            .expect("FETCH を発行できること");
        // エラー文言は契約として固定する
        let error = peer
            .recv_request_start()
            .await
            .expect_err("Session の自動拒否を Err として返すこと");
        assert!(
            error.to_string().contains("rejected by the session"),
            "自動拒否が分かるエラーであること: {error}"
        );
    })
    .await;
}

/// cmaf の track-property initData を SUBSCRIBE_OK の Track Property から取得して
/// 映像・音声を再生・録画できること
///
/// draft-ietf-moq-cmsf-02 §3.1 (Initialization data): cmaf の `initRef` が `track-property` を
/// 指す場合、CMAF Header は video なら VIDEO_CONFIG (0x0D)、audio なら AUDIO_CONFIG (0x0F) の
/// Track Property で届く。カタログには inline init を置かず、SUBSCRIBE_OK の Track Property
/// だけで初期化して、復号と録画の両方が動くことを確かめる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_subscribes_to_track_property_cmaf_tracks_and_records() {
    run_with_timeout(async {
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let keyframe = encode_vp8_keyframe(64, 48);
        let (video_init, video_chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, keyframe.as_slice())]],
        );
        let audio_packet = encode_opus_silence(48_000, 1);
        let (audio_init, audio_chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Audio,
            &opus_sample_entry(),
            &[&[(true, audio_packet.as_slice())]],
        );
        let path = std::env::temp_dir().join(format!(
            "moq-sub-peer-track-property-{}.mp4",
            std::process::id()
        ));
        std::fs::remove_file(&path).ok();
        let mut config = test_audio_config(server.local_addr());
        config.mp4 = Some(path.to_string_lossy().into_owned());
        let pipeline = RunningPipeline::start_with_config(config);
        let catalog_json = br#"{"version":"draft-02","tracks":[{"name":"video","packaging":"cmaf","isLive":true,"role":"video","codec":"vp8","bitrate":500000,"width":64,"height":48,"framerate":30,"initRef":"init-video"},{"name":"audio","packaging":"cmaf","isLive":true,"role":"audio","codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1","initRef":"init-audio"}],"initDataList":[{"id":"init-video","type":"track-property","data":"0x0D"},{"id":"init-audio","type":"track-property","data":"0x0F"}]}"#
            .to_vec();
        // 録画器は映像の最初のキーフレームより前に届いた音声を破棄するため、テストが映像
        // フレームを受け取ってから音声 Object を送る
        let (video_seen_tx, video_seen_rx) = tokio::sync::oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let mut peer = server
                .accept()
                .await
                .expect("client の接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    catalog_json,
                )],
            )
            .await;

            let video = accept_subscription_with_track_properties(
                &mut peer,
                8,
                MessageParameters::new(),
                track_properties_with_bytes(PROP_VIDEO_CONFIG, video_init),
            )
            .await;
            assert_eq!(
                video.track_name,
                b"video".to_vec(),
                "catalog の映像 track を購読すること"
            );
            let update = peer
                .recv_request_stream_message(video.request_id)
                .await
                .expect("映像の REQUEST_UPDATE を読めること");
            assert!(
                matches!(update, RequestStreamRead::Message(_)),
                "映像の request stream に REQUEST_UPDATE が届くこと: {update:?}"
            );

            let audio = accept_subscription_with_track_properties(
                &mut peer,
                9,
                MessageParameters::new(),
                track_properties_with_bytes(PROP_AUDIO_CONFIG, audio_init),
            )
            .await;
            assert_eq!(
                audio.track_name,
                b"audio".to_vec(),
                "catalog の音声 track を購読すること"
            );

            send_cmaf_object_subgroup_stream(&mut peer, 8, 0, 0, &video_chunks[0], false).await;
            video_seen_rx
                .await
                .expect("テストが映像フレームを受け取ること");
            send_cmaf_object_subgroup_stream(&mut peer, 9, 0, 0, &audio_chunks[0], false).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        let video_frame = pipeline.next_video().await;
        assert!(
            video_frame.decoded_us > 0,
            "Track Property の CMAF Header から映像を復号すること"
        );
        video_seen_tx
            .send(())
            .expect("peer が映像フレームの到着を待っていること");
        let audio_frame = pipeline.next_audio().await;
        assert_eq!(
            audio_frame.sample_rate, 48_000,
            "Track Property の CMAF Header から音声を復号すること"
        );
        pipeline.finish().await.expect("run が正常終了すること");
        let kinds = recorded_track_kinds(&path);
        assert!(
            kinds.contains(&shiguredo_mp4::TrackKind::Video),
            "録画に映像 track が含まれること: {kinds:?}"
        );
        assert!(
            kinds.contains(&shiguredo_mp4::TrackKind::Audio),
            "録画に音声 track が含まれること: {kinds:?}"
        );
        std::fs::remove_file(&path).ok();
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// cmaf 音声の object モードで Subgroup の到着順が入れ替わっても Object ID 順に
/// デコード・送出・録画すること
///
/// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping): object モードでは 1 Object が Object ID と
/// 等しい Subgroup ID の独立した Subgroup で届く。Object 1 を Object 0 より先に届け、
/// 並べ替えてから同じ復号器へ渡すことを実エンコーダ / デコーダで確かめる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_reorders_object_mode_cmaf_audio_subgroups_and_records() {
    run_with_timeout(async {
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let packet = encode_opus_silence(48_000, 1);
        let (init, chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Audio,
            &opus_sample_entry(),
            &[
                &[(true, packet.as_slice())],
                &[(true, packet.as_slice())],
            ],
        );
        let path = std::env::temp_dir().join(format!(
            "moq-sub-peer-audio-object-mode-{}.mp4",
            std::process::id()
        ));
        std::fs::remove_file(&path).ok();
        let mut config = test_audio_config(server.local_addr());
        config.video_enabled = false;
        config.mp4 = Some(path.to_string_lossy().into_owned());
        let pipeline = RunningPipeline::start_with_config(config);
        let catalog_json = format!(
            r#"{{"version":"draft-02","tracks":[{{"name":"audio","packaging":"cmaf","isLive":true,"role":"audio","codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1","initRef":"init","packagingMetadata":"streamMapping=object"}}],"initDataList":[{{"id":"init","type":"inline","data":"{}"}}]}}"#,
            Base64::encode_string(&init)
        )
        .into_bytes();
        let peer = tokio::spawn(async move {
            let mut peer = server
                .accept()
                .await
                .expect("client の接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    catalog_json,
                )],
            )
            .await;
            let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            assert_eq!(
                audio.track_name,
                b"audio".to_vec(),
                "catalog の音声 track を購読すること"
            );
            // Object 1 を先に送り、Object 0 を後に送る
            send_cmaf_object_subgroup_stream(&mut peer, 9, 4, 1, &chunks[1], true).await;
            send_cmaf_object_subgroup_stream(&mut peer, 9, 4, 0, &chunks[0], true).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        let first = pipeline.next_audio().await;
        assert_eq!(
            first.location,
            Some(Location {
                group_id: 4,
                object_id: 0,
            }),
            "到着が遅れた Object 0 を先に配送すること"
        );
        assert_eq!(first.pts_us, 0, "Object 0 の PTS が 0 であること");
        let second = pipeline.next_audio().await;
        assert_eq!(
            second.location,
            Some(Location {
                group_id: 4,
                object_id: 1,
            }),
            "Object 1 を Object 0 の後に配送すること"
        );
        assert_eq!(
            second.pts_us,
            i64::from(SAMPLE_DURATION) * 1_000_000 / i64::from(TIMESCALE),
            "Object 1 の PTS が sample の DTS から決まること"
        );
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            recorded_track_kinds(&path),
            vec![
                shiguredo_mp4::TrackKind::Audio,
                shiguredo_mp4::TrackKind::Audio,
            ],
            "録画も Object ID 順に 2 sample を書くこと"
        );
        std::fs::remove_file(&path).ok();
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// Track Property の CMAF Header が欠落した cmaf track を平文として扱わず、次の候補へ
/// フォールバックすること
///
/// draft-ietf-moq-cmsf-02 §3.1: cmaf の track-property initRef は SUBSCRIBE_OK の Track Property
/// から CMAF Header を得る。Track Property が欠落した場合は購読をキャンセルして次の候補を
/// 選び、欠落した track の Object を平文として復号しない。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_falls_back_when_track_property_init_is_missing() {
    run_with_timeout(async {
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let keyframe = encode_vp8_keyframe(64, 48);
        let (inline_init, chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[&[(true, keyframe.as_slice())]],
        );
        let catalog_json = format!(
            r#"{{"version":"draft-02","tracks":[{{"name":"video-track-property","packaging":"cmaf","isLive":true,"role":"video","codec":"vp8","bitrate":500000,"width":64,"height":48,"framerate":30,"initRef":"init-track-property"}},{{"name":"video-inline","packaging":"cmaf","isLive":true,"role":"video","codec":"vp8","bitrate":500000,"width":64,"height":48,"framerate":30,"initRef":"init-inline"}}],"initDataList":[{{"id":"init-track-property","type":"track-property","data":"0x0D"}},{{"id":"init-inline","type":"inline","data":"{}"}}]}}"#,
            Base64::encode_string(&inline_init)
        )
        .into_bytes();
        let pipeline = RunningPipeline::start(server.local_addr());
        let peer = tokio::spawn(async move {
            let mut peer = server
                .accept()
                .await
                .expect("client の接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    catalog_json,
                )],
            )
            .await;
            // 1 本目の track-property の購読には Track Property を付けずに SUBSCRIBE_OK を返す
            let first = accept_subscription(&mut peer, 8, MessageParameters::new()).await;
            assert_eq!(
                first.track_name,
                b"video-track-property".to_vec(),
                "最初は track-property の track を購読すること"
            );
            // 次の候補へフォールバックする
            let second = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            assert_eq!(
                second.track_name,
                b"video-inline".to_vec(),
                "Track Property が無い track の次に inline の track を購読すること"
            );
            let update = peer
                .recv_request_stream_message(second.request_id)
                .await
                .expect("映像の REQUEST_UPDATE を読めること");
            assert!(
                matches!(update, RequestStreamRead::Message(_)),
                "フォールバック後の映像 request stream に REQUEST_UPDATE が届くこと: {update:?}"
            );
            send_cmaf_object_subgroup_stream(&mut peer, 9, 0, 0, &chunks[0], false).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        let frame = pipeline.next_video().await;
        assert!(
            frame.decoded_us > 0,
            "フォールバックした inline の cmaf track を復号すること"
        );
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// SAP Type timeline track を購読し、timeline Object を受信・適用すること
///
/// カタログに映像と SAP Type timeline track を載せた publisher を用意し、moq-sub が
/// 映像に対応する timeline track を SUBSCRIBE して、独立 timeline (Object ID 0) と
/// incremental update (Object ID 1) を順に適用できることをログで確認する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_subscribes_to_the_sap_timeline_and_applies_timeline_objects() {
    run_with_timeout(async {
        let mut logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let pipeline = RunningPipeline::start(server.local_addr());
        // SAP timeline の Track Property に MSF_COMPRESSION=gzip を載せ、payload も gzip で送る
        let independent_timeline = shiguredo_moqt::msf::MsfEventTimeline::decode(
            br#"[{"L":[0,0],"data":[1,0]},{"L":[0,1],"data":[3,1000]}]"#,
        )
        .expect("独立 timeline のテストデータを decode できること");
        let incremental_timeline =
            shiguredo_moqt::msf::MsfEventTimeline::decode(br#"[{"L":[1,0],"data":[1,2000]}]"#)
                .expect("incremental timeline のテストデータを decode できること");
        let independent =
            shiguredo_moqt::msf::encode_event_timeline(&independent_timeline, MsfCompression::Gzip)
                .expect("独立 timeline を gzip にできること");
        let incremental =
            shiguredo_moqt::msf::encode_event_timeline(&incremental_timeline, MsfCompression::Gzip)
                .expect("incremental timeline を gzip にできること");
        let peer = tokio::spawn(async move {
            let mut peer = server
                .accept()
                .await
                .expect("client の接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_sap_timeline_catalog_json(16, 16),
                )],
            )
            .await;
            let video = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            assert_eq!(
                video.track_name,
                b"video".to_vec(),
                "選択した映像 track を購読すること"
            );
            let mut sap_properties = TrackProperties::new();
            sap_properties.push(TrackProperty {
                prop_type: shiguredo_moqt::track_properties::PROP_MSF_COMPRESSION,
                value: TrackPropertyValue::VarInt(MsfCompression::Gzip.value()),
            });
            let sap = accept_subscription_with_track_properties(
                &mut peer,
                10,
                MessageParameters::new(),
                sap_properties,
            )
            .await;
            assert_eq!(
                sap.track_name,
                b"sap-timeline".to_vec(),
                "映像に対応する SAP Type timeline track を購読すること"
            );
            assert!(
                sap.parameters
                    .location_filter_typed()
                    .expect("SAP timeline 購読の LOCATION_FILTER を読めること")
                    .is_none(),
                "起動時の SAP timeline 購読に位置フィルタを載せないこと"
            );
            assert_eq!(
                rendezvous_timeout_of(&sap.parameters),
                Some(10_000),
                "SAP timeline 購読に RENDEZVOUS_TIMEOUT を載せること"
            );
            send_sap_timeline_subgroup_stream(
                &mut peer,
                10,
                &[
                    (
                        Location {
                            group_id: 100,
                            object_id: 0,
                        },
                        independent,
                    ),
                    (
                        Location {
                            group_id: 100,
                            object_id: 1,
                        },
                        incremental,
                    ),
                ],
            )
            .await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(
            &mut logs,
            "Subscribed to the SAP type timeline track: namespace=moq.2dexample, name=sap-timeline",
        )
        .await;
        wait_for_log(
            &mut logs,
            "Applied the independent SAP type timeline: group_id=100, object_id=0, records=2",
        )
        .await;
        wait_for_log(
            &mut logs,
            "Applied the incremental SAP type timeline: group_id=100, object_id=1, records=3",
        )
        .await;
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// session 移行後も SAP Type timeline を再購読し、保持した状態へ適用すること
///
/// 移行先の SAP timeline 購読は旧 session で最後に受信した timeline Object の位置を
/// Location Filter の Absolute Start にし、受信済みの record は移行後も保持する。
/// 移行先で届いた incremental update が既存 record の後ろへ追加されることを確認する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_migrates_the_sap_timeline_and_keeps_its_records() {
    run_with_timeout(async {
        let mut logs = subscribe_run_logs();
        let mut server1 = TestPeerServer::start()
            .await
            .expect("移行元のサーバーを起動できること");
        let mut server2 = TestPeerServer::start()
            .await
            .expect("移行先のサーバーを起動できること");
        let peer2_uri = new_session_uri(server2.local_addr());
        let pipeline = RunningPipeline::start(server1.local_addr());
        let independent =
            br#"[{"L":[987650,0],"data":[1,0]},{"L":[987650,1],"data":[3,1000]}]"#.to_vec();
        let incremental = br#"[{"L":[987651,0],"data":[1,2000]}]"#.to_vec();
        // 移行を始める指示 (旧 session の timeline 適用をテストが観測してから送る)
        let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
        // 移行先の peer をテストの終了まで保持する指示
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        let peer2 = tokio::spawn(async move {
            let mut peer = server2
                .accept()
                .await
                .expect("移行先の接続を受理できること");
            peer.establish()
                .await
                .expect("移行先で SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 21, MessageParameters::new()).await;
            assert!(
                catalog.parameters.fill_parameters().is_some(),
                "移行先の catalog 購読に FILL_PARAMETERS が載ること"
            );
            let video = accept_subscription(&mut peer, 22, MessageParameters::new()).await;
            assert_eq!(
                video.track_name,
                b"video".to_vec(),
                "移行先でも映像 track を購読すること"
            );
            let sap = accept_subscription(&mut peer, 23, MessageParameters::new()).await;
            assert_eq!(
                sap.track_name,
                b"sap-timeline".to_vec(),
                "移行先でも SAP Type timeline track を購読すること"
            );
            assert_eq!(
                sap.parameters
                    .location_filter_typed()
                    .expect("SAP timeline 購読の LOCATION_FILTER を読めること"),
                Some(LocationFilter::AbsoluteStart {
                    start: Location {
                        group_id: 424_242,
                        object_id: 0,
                    },
                }),
                "移行先の SAP timeline 購読は最後に受信した位置から始めること"
            );
            send_sap_timeline_subgroup_stream(
                &mut peer,
                23,
                &[(
                    Location {
                        group_id: 424_242,
                        object_id: 1,
                    },
                    incremental,
                )],
            )
            .await;
            release_rx.await.expect("テストから終了指示が届くこと");
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        let peer1 = tokio::spawn(async move {
            let mut peer = server1
                .accept()
                .await
                .expect("移行元の接続を受理できること");
            peer.establish()
                .await
                .expect("移行元で SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_sap_timeline_catalog_json(16, 16),
                )],
            )
            .await;
            let _video = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            let sap = accept_subscription(&mut peer, 10, MessageParameters::new()).await;
            assert_eq!(
                sap.track_name,
                b"sap-timeline".to_vec(),
                "移行元で SAP Type timeline track を購読すること"
            );
            send_sap_timeline_subgroup_stream(
                &mut peer,
                10,
                &[(
                    Location {
                        group_id: 424_242,
                        object_id: 0,
                    },
                    independent,
                )],
            )
            .await;
            proceed_rx
                .await
                .expect("テストから GOAWAY の指示が届くこと");
            peer.send_goaway(peer2_uri, 5000)
                .await
                .expect("移行先を指す GOAWAY を送れること");
            peer.recv_close_code()
                .await
                .expect("旧 session の終了コードを観測できること")
        });

        wait_for_log(
            &mut logs,
            "Applied the independent SAP type timeline: group_id=424242, object_id=0, records=2",
        )
        .await;
        proceed_tx.send(()).expect("GOAWAY を指示できること");
        wait_for_log(
            &mut logs,
            "Applied the incremental SAP type timeline: group_id=424242, object_id=1, records=3",
        )
        .await;
        // 旧 session の close は run の移行後処理が行うため、shutdown で打ち切られる前に
        // 待つ。待ってから shutdown することで旧 session が NO_ERROR で閉じることを確認できる
        assert_eq!(
            tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer1)
                .await
                .expect("旧 session の close が上限時間内に完了すること")
                .expect("peer1 のタスクが panic しないこと"),
            0,
            "旧 session は NO_ERROR (0) で閉じること"
        );
        pipeline.finish().await.expect("run が正常終了すること");
        release_tx.send(()).expect("peer2 を終了できること");
        assert_eq!(
            peer2.await.expect("peer2 のタスクが panic しないこと"),
            0,
            "移行先の session は shutdown で NO_ERROR (0) で閉じること"
        );
    })
    .await;
}

/// SAP Type timeline の購読に失敗しても映像の再生を止めないこと
///
/// Track Property の MSF_COMPRESSION が未サポート値の場合、moq-sub は SAP timeline の
/// 購読だけをキャンセルし、映像の購読と pipeline を継続する。SAP timeline は映像の補助
/// 情報であり、購読できなくても media の再生を止めない。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_continues_when_the_sap_timeline_track_property_is_invalid() {
    run_with_timeout(async {
        let mut logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let pipeline = RunningPipeline::start(server.local_addr());
        let peer = tokio::spawn(async move {
            let mut peer = server
                .accept()
                .await
                .expect("client の接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_sap_timeline_catalog_json(16, 16),
                )],
            )
            .await;
            let _video = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
            let mut sap_properties = TrackProperties::new();
            sap_properties.push(TrackProperty {
                prop_type: shiguredo_moqt::track_properties::PROP_MSF_COMPRESSION,
                // 2 以上は未サポート値 (draft-ietf-moq-msf-02 §12.1.1)
                value: TrackPropertyValue::VarInt(2),
            });
            let _sap = accept_subscription_with_track_properties(
                &mut peer,
                10,
                MessageParameters::new(),
                sap_properties,
            )
            .await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(
            &mut logs,
            "Not subscribing to the SAP type timeline track \"sap-timeline\": its MSF_COMPRESSION track property is invalid",
        )
        .await;
        pipeline
            .finish()
            .await
            .expect("SAP timeline の購読失敗後も run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// PUBLISH 由来の video が PUBLISH_DONE で終わってもパイプラインを終了せず、
/// 同じ Full Track Name の新しい PUBLISH の Object を再生へ引き継ぐこと
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_hands_off_to_a_new_publish_with_the_same_track_name() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let packet = encode_opus_silence(48_000, 1);
        let keyframe = encode_vp8_keyframe(640, 480);
        let (stream_tx, stream_rx) = tokio::sync::oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(640, 480),
                )],
            )
            .await;
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_request_ok(tracks.request_id)
                .await
                .expect("SUBSCRIBE_TRACKS_OK を返せること");

            let mut video_parameters = MessageParameters::new();
            video_parameters.push(MessageParameter {
                param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                value: MessageParameterValue::VarInt(tracks.request_id),
            });
            let old_video_request_id = peer
                .next_request_id()
                .expect("旧 video PUBLISH の Request ID を採番できること");
            peer.send_request_start(ControlMessage::Publish(Publish {
                request_id: old_video_request_id,
                track_namespace: test_track_namespace(),
                track_name: b"video".to_vec(),
                track_alias: 42,
                parameters: video_parameters.clone(),
                track_properties: TrackProperties::new(),
            }))
            .await
            .expect("旧 video PUBLISH を送れること");
            let response = peer
                .recv_response(old_video_request_id)
                .await
                .expect("旧 video PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "旧 video PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );

            let mut audio_parameters = MessageParameters::new();
            audio_parameters.push(MessageParameter {
                param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                value: MessageParameterValue::VarInt(tracks.request_id),
            });
            let audio_request_id = peer
                .next_request_id()
                .expect("audio PUBLISH の Request ID を採番できること");
            peer.send_request_start(ControlMessage::Publish(Publish {
                request_id: audio_request_id,
                track_namespace: test_track_namespace(),
                track_name: b"audio".to_vec(),
                track_alias: 43,
                parameters: audio_parameters,
                track_properties: TrackProperties::new(),
            }))
            .await
            .expect("audio PUBLISH を送れること");
            let response = peer
                .recv_response(audio_request_id)
                .await
                .expect("audio PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "audio PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );

            // TestPeer の Session は raw で送った PUBLISH を購読として登録しないため、
            // 開いた request stream に PUBLISH_DONE を直接書く
            peer.send_opened_request_message(
                old_video_request_id,
                ControlMessage::PublishDone(PublishDone {
                    status_code: PUBLISH_DONE_TRACK_ENDED,
                    stream_count: 0,
                    reason: ReasonPhrase::new("").expect("空の reason を作れること"),
                }),
            )
            .await
            .expect("旧 video の PUBLISH_DONE を送れること");

            // 旧 PUBLISH の drain が終わる前に、同じ Full Track Name の新しい PUBLISH を送る。
            // Track Properties を変えて再初期化の経路も通す
            let new_video_request_id = peer
                .next_request_id()
                .expect("新 video PUBLISH の Request ID を採番できること");
            let mut new_video_properties = TrackProperties::new();
            new_video_properties.push(TrackProperty {
                prop_type: PROP_CODEC_STRING,
                value: TrackPropertyValue::Bytes(b"vp8".to_vec()),
            });
            peer.send_request_start(ControlMessage::Publish(Publish {
                request_id: new_video_request_id,
                track_namespace: test_track_namespace(),
                track_name: b"video".to_vec(),
                track_alias: 146,
                parameters: video_parameters,
                track_properties: new_video_properties,
            }))
            .await
            .expect("新 video PUBLISH を送れること");
            // 旧 PUBLISH の drain 完了前に新しい alias の stream を送り、待機されることを確かめる
            stream_rx.await.expect("stream を送る指示が届くこと");
            send_video_subgroup_stream(&mut peer, 146, 1, 0, 90_000, &keyframe).await;
            let response = peer
                .recv_response(new_video_request_id)
                .await
                .expect("新 video PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "新 video PUBLISH が引き継ぎで PUBLISH_OK になること: {response:?}"
            );

            send_audio_subgroup_stream(&mut peer, 43, 0, 0, 0, &packet).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(&mut run_logs, "alias=146, kind=Video").await;
        stream_tx.send(()).expect("stream を送る指示を送れること");
        wait_for_log(
            &mut run_logs,
            "Keeping the existing audio decoder across the video handoff reinitialization",
        )
        .await;
        wait_for_log(&mut run_logs, "kind=Video, alias=146").await;
        let video = pipeline.next_video().await;
        assert_eq!(video.width, 640, "新しい PUBLISH の映像が復号されること");
        assert_eq!(
            video.timestamp_us,
            Some(1_000_000),
            "新しい Group の映像が再生されること"
        );
        let frame = pipeline.next_audio().await;
        assert_eq!(frame.pts_us, 0, "audio の再生が続くこと");
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// --subscribe-tracks 有効時に catalog の isComplete=true を受けたら pipeline を終了すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_ends_when_catalog_is_complete() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(640, 480),
                )],
            )
            .await;
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_request_ok(tracks.request_id)
                .await
                .expect("SUBSCRIBE_TRACKS_OK を返せること");
            for (track_name, alias) in [(&b"video"[..], 42u64), (&b"audio"[..], 43u64)] {
                let request_id = peer
                    .next_request_id()
                    .expect("PUBLISH の Request ID を採番できること");
                let mut parameters = MessageParameters::new();
                parameters.push(MessageParameter {
                    param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                    value: MessageParameterValue::VarInt(tracks.request_id),
                });
                peer.send_request_start(ControlMessage::Publish(Publish {
                    request_id,
                    track_namespace: test_track_namespace(),
                    track_name: track_name.to_vec(),
                    track_alias: alias,
                    parameters,
                    track_properties: TrackProperties::new(),
                }))
                .await
                .expect("PUBLISH を送れること");
                let response = peer
                    .recv_response(request_id)
                    .await
                    .expect("PUBLISH への応答を読めること");
                assert!(
                    matches!(response, ControlMessage::RequestOk(_)),
                    "PUBLISH が PUBLISH_OK で受理されること: {response:?}"
                );
            }
            send_catalog_subgroup_stream(
                &mut peer,
                7,
                &[(
                    Location {
                        group_id: 1,
                        object_id: 0,
                    },
                    br#"{"version":"draft-02","isComplete":true,"tracks":[]}"#.to_vec(),
                )],
            )
            .await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(&mut run_logs, "Catalog is complete").await;
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// --subscribe-tracks 有効時に選択した PUBLISH 由来 media Track がすべて isLive=false になったら終了すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_ends_when_all_selected_publish_tracks_are_not_live() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(640, 480),
                )],
            )
            .await;
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_request_ok(tracks.request_id)
                .await
                .expect("SUBSCRIBE_TRACKS_OK を返せること");
            for (track_name, alias) in [(&b"video"[..], 42u64), (&b"audio"[..], 43u64)] {
                let request_id = peer
                    .next_request_id()
                    .expect("PUBLISH の Request ID を採番できること");
                let mut parameters = MessageParameters::new();
                parameters.push(MessageParameter {
                    param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                    value: MessageParameterValue::VarInt(tracks.request_id),
                });
                peer.send_request_start(ControlMessage::Publish(Publish {
                    request_id,
                    track_namespace: test_track_namespace(),
                    track_name: track_name.to_vec(),
                    track_alias: alias,
                    parameters,
                    track_properties: TrackProperties::new(),
                }))
                .await
                .expect("PUBLISH を送れること");
                let response = peer
                    .recv_response(request_id)
                    .await
                    .expect("PUBLISH への応答を読めること");
                assert!(
                    matches!(response, ControlMessage::RequestOk(_)),
                    "PUBLISH が PUBLISH_OK で受理されること: {response:?}"
                );
            }
            send_catalog_subgroup_stream(
                &mut peer,
                7,
                &[(
                    Location {
                        group_id: 1,
                        object_id: 0,
                    },
                    br#"{"version":"draft-02","tracks":[{"name":"video","packaging":"loc","isLive":false,"codec":"vp8","bitrate":500000,"width":640,"height":480,"framerate":30},{"name":"audio","packaging":"loc","isLive":false,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1"}]}"#.to_vec(),
                )],
            )
            .await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(&mut run_logs, "All selected PUBLISH media tracks are no longer live: tracks=video,audio; ending the pipeline").await;
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// --subscribe-tracks 有効時の audio-only 構成で、選択した音声 Track の
/// isLive=false を受けたらパイプラインを終了すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_ends_when_an_audio_only_publish_track_is_not_live() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    audio_catalog_json(),
                )],
            )
            .await;
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_request_ok(tracks.request_id)
                .await
                .expect("SUBSCRIBE_TRACKS_OK を返せること");
            let request_id = peer
                .next_request_id()
                .expect("PUBLISH の Request ID を採番できること");
            let mut parameters = MessageParameters::new();
            parameters.push(MessageParameter {
                param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                value: MessageParameterValue::VarInt(tracks.request_id),
            });
            peer.send_request_start(ControlMessage::Publish(Publish {
                request_id,
                track_namespace: test_track_namespace(),
                track_name: b"audio".to_vec(),
                track_alias: 43,
                parameters,
                track_properties: TrackProperties::new(),
            }))
            .await
            .expect("PUBLISH を送れること");
            let response = peer
                .recv_response(request_id)
                .await
                .expect("PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );
            send_catalog_subgroup_stream(
                &mut peer,
                7,
                &[(
                    Location {
                        group_id: 1,
                        object_id: 0,
                    },
                    br#"{"version":"draft-02","tracks":[{"name":"audio","packaging":"loc","isLive":false,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1"}]}"#.to_vec(),
                )],
            )
            .await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(&mut run_logs, "All selected PUBLISH media tracks are no longer live: tracks=audio; ending the pipeline").await;
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// PUBLISH 購読の request stream が reset されたあと、同じ Full Track Name の
/// 新しい PUBLISH を handoff として受理すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_hands_off_after_publish_request_stream_reset() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let keyframe = encode_vp8_keyframe(640, 480);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(640, 480),
                )],
            )
            .await;
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_request_ok(tracks.request_id)
                .await
                .expect("SUBSCRIBE_TRACKS_OK を返せること");
            let mut video_request_id = None;
            let mut video_parameters = None;
            for (track_name, alias) in [(&b"video"[..], 42u64), (&b"audio"[..], 43u64)] {
                let request_id = peer
                    .next_request_id()
                    .expect("PUBLISH の Request ID を採番できること");
                let mut parameters = MessageParameters::new();
                parameters.push(MessageParameter {
                    param_type: PARAM_SUBSCRIBE_TRACKS_ID,
                    value: MessageParameterValue::VarInt(tracks.request_id),
                });
                peer.send_request_start(ControlMessage::Publish(Publish {
                    request_id,
                    track_namespace: test_track_namespace(),
                    track_name: track_name.to_vec(),
                    track_alias: alias,
                    parameters: parameters.clone(),
                    track_properties: TrackProperties::new(),
                }))
                .await
                .expect("PUBLISH を送れること");
                let response = peer
                    .recv_response(request_id)
                    .await
                    .expect("PUBLISH への応答を読めること");
                assert!(
                    matches!(response, ControlMessage::RequestOk(_)),
                    "PUBLISH が PUBLISH_OK で受理されること: {response:?}"
                );
                if track_name == b"video" {
                    video_request_id = Some(request_id);
                    video_parameters = Some(parameters);
                }
            }
            peer.reset_opened_request(
                video_request_id.expect("video の Request ID があること"),
                0x1,
            )
            .await
            .expect("video の request stream を reset できること");

            let new_video_request_id = peer
                .next_request_id()
                .expect("新 video PUBLISH の Request ID を採番できること");
            peer.send_request_start(ControlMessage::Publish(Publish {
                request_id: new_video_request_id,
                track_namespace: test_track_namespace(),
                track_name: b"video".to_vec(),
                track_alias: 147,
                parameters: video_parameters.expect("video の parameters があること"),
                track_properties: TrackProperties::new(),
            }))
            .await
            .expect("新 video PUBLISH を送れること");
            let response = peer
                .recv_response(new_video_request_id)
                .await
                .expect("新 video PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "reset 後の新 video PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );
            send_video_subgroup_stream(&mut peer, 147, 1, 0, 90_000, &keyframe).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(&mut run_logs, "kind=Video, alias=147").await;
        let video = pipeline.next_video().await;
        assert_eq!(
            video.width, 640,
            "reset 後の新しい PUBLISH の映像が復号されること"
        );
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// GOAWAY 移行後に SUBSCRIBE_TRACKS を再送し、移行先の新しい PUBLISH を handoff で
/// 再生へ引き継ぐこと
///
/// 移行先で video / audio の SUBSCRIBE を張り直すと PUBLISH と二重の購読になるため、
/// 移行先が catalog の SUBSCRIBE の次に SUBSCRIBE_TRACKS を受理することを確かめる。
/// 移行先の新しい PUBLISH は PUBLISH_OK まで保留され、旧 session の最後の位置より後の
/// Object が再生される。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_hands_off_after_goaway_migration_to_a_new_publish() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server1 = TestPeerServer::start()
            .await
            .expect("移行元のサーバーを起動できること");
        let mut server2 = TestPeerServer::start()
            .await
            .expect("移行先のサーバーを起動できること");
        let peer2_uri = new_session_uri(server2.local_addr());
        let mut config = test_audio_config(server1.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let packet = encode_opus_silence(48_000, 1);
        let keyframe = encode_vp8_keyframe(64, 48);
        let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel::<()>();
        let peer2_keyframe = keyframe.clone();
        let peer2_packet = packet.clone();

        let peer2 = tokio::spawn(async move {
            let mut peer = server2
                .accept()
                .await
                .expect("移行先の接続を受理できること");
            peer.establish()
                .await
                .expect("移行先で SETUP を交換できること");
            // catalog は移行先でも FILL_PARAMETERS 付きで張り直される
            let catalog = accept_subscription(&mut peer, 21, MessageParameters::new()).await;
            assert!(
                catalog.parameters.fill_parameters().is_some(),
                "移行先の catalog 購読に FILL_PARAMETERS が載ること"
            );
            // 移行先で次に届くのは SUBSCRIBE_TRACKS であること。video / audio の
            // SUBSCRIBE が先に届く実装では、このテストは SUBSCRIBE_TRACKS を待てずに失敗する
            let tracks_request_id = accept_subscribe_tracks(&mut peer).await;
            let new_video_request_id = send_subscribe_tracks_publish(
                &mut peer,
                b"video",
                2311,
                tracks_request_id,
                TrackProperties::new(),
            )
            .await;
            let response = peer
                .recv_response(new_video_request_id)
                .await
                .expect("移行先の新 video PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "移行先の新 video PUBLISH が handoff で PUBLISH_OK になること: {response:?}"
            );
            let new_audio_request_id = send_subscribe_tracks_publish(
                &mut peer,
                b"audio",
                2312,
                tracks_request_id,
                TrackProperties::new(),
            )
            .await;
            let response = peer
                .recv_response(new_audio_request_id)
                .await
                .expect("移行先の新 audio PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "移行先の新 audio PUBLISH が handoff で PUBLISH_OK になること: {response:?}"
            );
            send_video_subgroup_stream(&mut peer, 2311, 1, 0, 90_000, &peer2_keyframe).await;
            send_audio_subgroup_stream(&mut peer, 2312, 1, 0, 960, &peer2_packet).await;
            peer.recv_close_code()
                .await
                .expect("移行先の shutdown の CONNECTION_CLOSE を観測できること")
        });

        let peer1 = tokio::spawn(async move {
            let mut peer = server1
                .accept()
                .await
                .expect("移行元の接続を受理できること");
            peer.establish()
                .await
                .expect("移行元で SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(64, 48),
                )],
            )
            .await;
            let tracks_request_id = accept_subscribe_tracks(&mut peer).await;
            let old_video_request_id = send_subscribe_tracks_publish(
                &mut peer,
                b"video",
                2301,
                tracks_request_id,
                TrackProperties::new(),
            )
            .await;
            let response = peer
                .recv_response(old_video_request_id)
                .await
                .expect("移行元の旧 video PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "移行元の旧 video PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );
            let old_audio_request_id = send_subscribe_tracks_publish(
                &mut peer,
                b"audio",
                2302,
                tracks_request_id,
                TrackProperties::new(),
            )
            .await;
            let response = peer
                .recv_response(old_audio_request_id)
                .await
                .expect("移行元の旧 audio PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "移行元の旧 audio PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );
            send_video_subgroup_stream(&mut peer, 2301, 0, 0, 0, &keyframe).await;
            send_audio_subgroup_stream(&mut peer, 2302, 0, 0, 0, &packet).await;
            proceed_rx
                .await
                .expect("テストから GOAWAY の指示が届くこと");
            peer.send_goaway(peer2_uri, 5000)
                .await
                .expect("移行先を指す GOAWAY を送れること");
            peer.recv_close_code()
                .await
                .expect("移行元の終了コードを観測できること")
        });

        let first_video = pipeline.next_video().await;
        assert_eq!(first_video.width, 64, "移行前の映像が復号されること");
        assert_eq!(
            first_video.timestamp_us,
            Some(0),
            "移行前の映像の PTS が 0 であること"
        );
        let first_audio = pipeline.next_audio().await;
        assert_eq!(first_audio.pts_us, 0, "移行前の音声が再生されること");
        proceed_tx.send(()).expect("GOAWAY を指示できること");
        // 移行先で新しい PUBLISH が handoff で確立したことをログで観測する。
        // ログの alias は他テストと取り違えない値にしてある
        wait_for_log(&mut run_logs, "kind=Video, alias=2311").await;
        let video = pipeline.next_video().await;
        assert_eq!(
            video.width, 64,
            "移行先の新しい PUBLISH の映像が復号されること"
        );
        assert_eq!(
            video.timestamp_us,
            Some(1_000_000),
            "移行先の新しい Group の映像が再生されること"
        );
        let audio = pipeline.next_audio().await;
        assert_eq!(
            audio.pts_us, 20_000,
            "移行先の新しい PUBLISH の音声が再生されること"
        );
        // 旧 session の close は run の移行後処理が行うため、shutdown で打ち切られる前に
        // 待つ
        assert_eq!(
            tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer1)
                .await
                .expect("旧 session の close が上限時間内に完了すること")
                .expect("peer1 のタスクが panic しないこと"),
            0,
            "旧 session は NO_ERROR (0) で閉じること"
        );
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer2.await.expect("peer2 のタスクが panic しないこと"),
            0,
            "移行先の session は NO_ERROR (0) で閉じること"
        );
    })
    .await;
}

/// handoff 後の新しい alias の datagram が再生経路へ配送されること
///
/// 旧 PUBLISH の stream を開いたままにして drain を止め、新しい PUBLISH が handoff の
/// 待機に入ることを確かめてから旧 stream を終端する。新しい alias の datagram は
/// handoff の完了後に送り、新しい Group の音声として再生されることを確認する。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_delivers_a_datagram_for_a_handed_off_publish() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let packet = encode_opus_silence(48_000, 1);
        let (new_publish_tx, new_publish_rx) = tokio::sync::oneshot::channel::<()>();
        let (datagram_tx, datagram_rx) = tokio::sync::oneshot::channel::<()>();
        let (finish_old_tx, finish_old_rx) = tokio::sync::oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    audio_catalog_json(),
                )],
            )
            .await;
            let tracks_request_id = accept_subscribe_tracks(&mut peer).await;
            let old_audio_request_id = send_subscribe_tracks_publish(
                &mut peer,
                b"audio",
                2321,
                tracks_request_id,
                TrackProperties::new(),
            )
            .await;
            let response = peer
                .recv_response(old_audio_request_id)
                .await
                .expect("旧 audio PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "旧 audio PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );
            let mut old_stream =
                send_audio_subgroup_stream_keep_open(&mut peer, 2321, 0, 0, 0, &packet).await;
            // 旧 PUBLISH の drain を stream が開いている間は完了させない
            send_publish_done_on_opened_request(&mut peer, old_audio_request_id, 61001).await;
            new_publish_rx
                .await
                .expect("テストから新しい PUBLISH の送信指示が届くこと");
            let new_audio_request_id = send_subscribe_tracks_publish(
                &mut peer,
                b"audio",
                2322,
                tracks_request_id,
                TrackProperties::new(),
            )
            .await;
            // 旧 PUBLISH の drain 完了前に新しい alias の datagram を送り、待機バッファへ
            // 保持されてから配送されることを確かめる
            datagram_rx
                .await
                .expect("テストから datagram の送信指示が届くこと");
            let properties = audio_loc_properties(960, 48_000, None);
            let datagram = object_datagram_wire(2322, 1, 0, Some(&properties), &packet, None);
            peer.send_datagram(&datagram)
                .await
                .expect("待機中の新しい alias の datagram を送れること");
            finish_old_rx
                .await
                .expect("テストから旧 stream の終端指示が届くこと");
            old_stream
                .finish()
                .await
                .expect("旧音声の subgroup stream を FIN できること");
            let response = peer
                .recv_response(new_audio_request_id)
                .await
                .expect("新 audio PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "新 audio PUBLISH が handoff で PUBLISH_OK になること: {response:?}"
            );
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        let first = pipeline.next_audio().await;
        assert_eq!(first.pts_us, 0, "旧 PUBLISH の音声が再生されること");
        // 旧 PUBLISH の PUBLISH_DONE が処理されたことをログで観測してから新しい
        // PUBLISH を送る。stream_count は他テストと取り違えない値にしてある
        wait_for_log(&mut run_logs, "stream_count=61001").await;
        new_publish_tx
            .send(())
            .expect("新しい PUBLISH の送信を指示できること");
        // 新しい PUBLISH が handoff の待機に入ったことをログで観測する
        wait_for_log(&mut run_logs, "alias=2322, kind=Audio").await;
        datagram_tx
            .send(())
            .expect("datagram の送信を指示できること");
        wait_for_log(
            &mut run_logs,
            "Deferring a datagram for the pending PUBLISH handoff: alias=2322",
        )
        .await;
        finish_old_tx
            .send(())
            .expect("旧 stream の終端を指示できること");
        let frame = pipeline.next_audio().await;
        assert_eq!(
            frame.pts_us, 20_000,
            "handoff 後の新しい alias の datagram が再生されること"
        );
        let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
        pipeline.finish().await.expect("run が正常終了すること");
        assert!(
            drain_audio(&audio_rx).is_empty(),
            "届いた音声 Object が 2 つだけであること"
        );
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// --subscribe-tracks 有効時の video-only 構成で、選択した映像 Track の
/// isLive=false を受けたらパイプラインを終了すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_ends_when_a_video_only_publish_track_is_not_live() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_catalog_json(64, 48),
                )],
            )
            .await;
            let tracks_request_id = accept_subscribe_tracks(&mut peer).await;
            let video_request_id = send_subscribe_tracks_publish(
                &mut peer,
                b"video",
                2361,
                tracks_request_id,
                TrackProperties::new(),
            )
            .await;
            let response = peer
                .recv_response(video_request_id)
                .await
                .expect("video PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "video PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );
            send_catalog_subgroup_stream(
                &mut peer,
                7,
                &[(
                    Location {
                        group_id: 1,
                        object_id: 0,
                    },
                    br#"{"version":"draft-02","tracks":[{"name":"video","packaging":"loc","isLive":false,"codec":"vp8","bitrate":500000,"width":64,"height":48,"framerate":30}]}"#.to_vec(),
                )],
            )
            .await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(&mut run_logs, "All selected PUBLISH media tracks are no longer live: tracks=video; ending the pipeline").await;
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// SUBSCRIBE へフォールバックした video / audio の PUBLISH_DONE が従来どおり
/// 恒久終了となり、全 media track の終了としてパイプラインを終えること
///
/// --subscribe-tracks 有効時に SUBSCRIBE_TRACKS が拒否されて video / audio を
/// SUBSCRIBE で購読した場合、両方の PUBLISH_DONE は `permanently_ended_tracks` に
/// 入り `all_media_tracks_ended` の判定に使われる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_ends_when_fallback_subscribe_tracks_end_by_publish_done() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    video_and_audio_catalog_json(64, 48),
                )],
            )
            .await;
            let message = peer
                .recv_request_start()
                .await
                .expect("SUBSCRIBE_TRACKS を受理できること");
            let ControlMessage::SubscribeTracks(tracks) = message else {
                panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
            };
            peer.send_request_error(
                tracks.request_id,
                shiguredo_moqt::error::REQUEST_NOT_SUPPORTED,
                0,
                "subscribe tracks is not supported",
            )
            .await
            .expect("SUBSCRIBE_TRACKS を REQUEST_ERROR で拒否できること");
            // フォールバックした video / audio の SUBSCRIBE を受理する
            let mut video_request_id = None;
            let mut audio_request_id = None;
            for alias in [11u64, 12u64] {
                let subscribe =
                    accept_subscription(&mut peer, alias, MessageParameters::new()).await;
                if subscribe.track_name == b"video" {
                    video_request_id = Some(subscribe.request_id);
                } else if subscribe.track_name == b"audio" {
                    audio_request_id = Some(subscribe.request_id);
                }
            }
            let video_request_id = video_request_id.expect("映像の SUBSCRIBE が届くこと");
            let audio_request_id = audio_request_id.expect("音声の SUBSCRIBE が届くこと");
            // 両方の SUBSCRIBE を PUBLISH_DONE で終端すると、恒久終了した media track が
            // video / audio の両方になってパイプラインが終了する
            peer.send_publish_done(video_request_id, PUBLISH_DONE_TRACK_ENDED, 0)
                .await
                .expect("video の PUBLISH_DONE を送れること");
            peer.send_publish_done(audio_request_id, PUBLISH_DONE_TRACK_ENDED, 0)
                .await
                .expect("audio の PUBLISH_DONE を送れること");
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(
            &mut run_logs,
            "All media tracks ended permanently: ending the pipeline",
        )
        .await;
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// audio の object モードの並べ替え状態が handoff でリセットされること
///
/// 旧 PUBLISH で Object 0 を待つ Object 1 を保留させたまま新しい PUBLISH へ引き継ぐ。
/// 並べ替え状態をリセットしていないと、新しい PUBLISH の Group 1 Object 0 が届いた
/// 時点で旧 PUBLISH の保留 Object 1 が先に配送されてしまう。リセット後は新しい
/// PUBLISH の Object だけが配送されることを位置で確かめる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_resets_audio_object_mode_state_when_a_publish_is_handed_off() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let packet = encode_opus_silence(48_000, 1);
        let (init, chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Audio,
            &opus_sample_entry(),
            &[
                &[(true, packet.as_slice())],
                &[(true, packet.as_slice())],
            ],
        );
        let catalog_json = format!(
            r#"{{"version":"draft-02","tracks":[{{"name":"audio","packaging":"cmaf","isLive":true,"role":"audio","codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1","initRef":"init","packagingMetadata":"streamMapping=object"}}],"initDataList":[{{"id":"init","type":"inline","data":"{}"}}]}}"#,
            Base64::encode_string(&init)
        )
        .into_bytes();
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        let pipeline = RunningPipeline::start_with_config(config);
        let (new_publish_tx, new_publish_rx) = tokio::sync::oneshot::channel::<()>();
        let (finish_old_tx, finish_old_rx) = tokio::sync::oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    catalog_json,
                )],
            )
            .await;
            let tracks_request_id = accept_subscribe_tracks(&mut peer).await;
            let old_audio_request_id = send_subscribe_tracks_publish(
                &mut peer,
                b"audio",
                2421,
                tracks_request_id,
                TrackProperties::new(),
            )
            .await;
            let response = peer
                .recv_response(old_audio_request_id)
                .await
                .expect("旧 audio PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "旧 audio PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );
            // Object 0 を送らずに Object 1 だけを送り、旧 PUBLISH の並べ替えバッファへ
            // 保留させる。stream は開いたままにして旧 PUBLISH の drain を止める
            let mut old_stream = send_cmaf_object_subgroup_stream_keep_open(
                &mut peer, 2421, 0, 1, &chunks[1], true,
            )
            .await;
            send_publish_done_on_opened_request(&mut peer, old_audio_request_id, 61002).await;
            new_publish_rx
                .await
                .expect("テストから新しい PUBLISH の送信指示が届くこと");
            let new_audio_request_id = send_subscribe_tracks_publish(
                &mut peer,
                b"audio",
                2422,
                tracks_request_id,
                TrackProperties::new(),
            )
            .await;
            finish_old_rx
                .await
                .expect("テストから旧 stream の終端指示が届くこと");
            old_stream
                .finish()
                .await
                .expect("旧音声の subgroup stream を FIN できること");
            let response = peer
                .recv_response(new_audio_request_id)
                .await
                .expect("新 audio PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "新 audio PUBLISH が handoff で PUBLISH_OK になること: {response:?}"
            );
            // 新しい PUBLISH の Group 1 を Object 0 から順に送る
            send_cmaf_object_subgroup_stream(&mut peer, 2422, 1, 0, &chunks[0], true).await;
            send_cmaf_object_subgroup_stream(&mut peer, 2422, 1, 1, &chunks[1], true).await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        wait_for_log(&mut run_logs, "stream_count=61002").await;
        new_publish_tx
            .send(())
            .expect("新しい PUBLISH の送信を指示できること");
        wait_for_log(&mut run_logs, "alias=2422, kind=Audio").await;
        finish_old_tx
            .send(())
            .expect("旧 stream の終端を指示できること");
        let first = pipeline.next_audio().await;
        assert_eq!(
            first.location,
            Some(Location {
                group_id: 1,
                object_id: 0,
            }),
            "handoff 後に旧 PUBLISH の保留 Object が配送されず、新しい PUBLISH の Object 0 が先に届くこと"
        );
        let second = pipeline.next_audio().await;
        assert_eq!(
            second.location,
            Some(Location {
                group_id: 1,
                object_id: 1,
            }),
            "新しい PUBLISH の Object 1 が Object 0 の後に届くこと"
        );
        let audio_rx = std::sync::Arc::clone(&pipeline.audio_rx);
        pipeline.finish().await.expect("run が正常終了すること");
        assert!(
            drain_audio(&audio_rx).is_empty(),
            "届いた音声 Object が 2 つだけであること"
        );
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

/// 待機中の新しい PUBLISH が PUBLISH_DONE / request stream reset で終端したとき、
/// handoff の待機と alias を掃除し、同じ alias の後続 PUBLISH を受理できること
///
/// `terminate_pending_by_reset` が真なら待機中の PUBLISH の request stream を reset し、
/// 偽なら PUBLISH_DONE で終端する。どちらの場合も待機中の stream task が中止され、
/// 同じ alias を再利用した後続 PUBLISH が handoff で再生へ引き継がる。
async fn run_cleans_up_a_pending_publish(
    old_alias: u64,
    pending_alias: u64,
    old_publish_done_stream_count: u64,
    terminate_pending_by_reset: bool,
) {
    let mut run_logs = subscribe_run_logs();
    let mut server = TestPeerServer::start()
        .await
        .expect("テスト用サーバーを起動できること");
    let mut config = test_audio_config(server.local_addr());
    config.subscribe_tracks = true;
    let pipeline = RunningPipeline::start_with_config(config);
    let keyframe = encode_vp8_keyframe(64, 48);
    let (new_publish_tx, new_publish_rx) = tokio::sync::oneshot::channel::<()>();
    let (send_pending_stream_tx, send_pending_stream_rx) = tokio::sync::oneshot::channel::<()>();
    let (terminate_pending_tx, terminate_pending_rx) = tokio::sync::oneshot::channel::<()>();
    let (reuse_alias_tx, reuse_alias_rx) = tokio::sync::oneshot::channel::<()>();
    let (finish_old_tx, finish_old_rx) = tokio::sync::oneshot::channel::<()>();
    let peer = tokio::spawn(async move {
        let mut peer = server.accept().await.expect("接続を受理できること");
        peer.establish().await.expect("SETUP を交換できること");
        let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
        send_catalog_fill_fetch_stream(
            &mut peer,
            catalog.request_id,
            &[(
                Location {
                    group_id: 0,
                    object_id: 0,
                },
                video_catalog_json(64, 48),
            )],
        )
        .await;
        let tracks_request_id = accept_subscribe_tracks(&mut peer).await;
        let old_video_request_id = send_subscribe_tracks_publish(
            &mut peer,
            b"video",
            old_alias,
            tracks_request_id,
            TrackProperties::new(),
        )
        .await;
        let response = peer
            .recv_response(old_video_request_id)
            .await
            .expect("旧 video PUBLISH への応答を読めること");
        assert!(
            matches!(response, ControlMessage::RequestOk(_)),
            "旧 video PUBLISH が PUBLISH_OK で受理されること: {response:?}"
        );
        // 旧 PUBLISH の受信 stream を開いたままにして drain の完了を止める
        let mut old_stream = send_video_subgroup_header_keep_open(&mut peer, old_alias, 0).await;
        send_publish_done_on_opened_request(
            &mut peer,
            old_video_request_id,
            old_publish_done_stream_count,
        )
        .await;
        new_publish_rx
            .await
            .expect("テストから新しい PUBLISH の送信指示が届くこと");
        let pending_video_request_id = send_subscribe_tracks_publish(
            &mut peer,
            b"video",
            pending_alias,
            tracks_request_id,
            TrackProperties::new(),
        )
        .await;
        send_pending_stream_rx
            .await
            .expect("テストから待機中 alias の stream の送信指示が届くこと");
        // handoff の待機中に新しい alias の stream を送り、stream task を待たせる
        send_video_subgroup_stream(&mut peer, pending_alias, 1, 0, 90_000, &keyframe).await;
        terminate_pending_rx
            .await
            .expect("テストから待機中の PUBLISH の終端指示が届くこと");
        if terminate_pending_by_reset {
            peer.reset_opened_request(pending_video_request_id, 0x1)
                .await
                .expect("待機中の PUBLISH の request stream を reset できること");
        } else {
            send_publish_done_on_opened_request(
                &mut peer,
                pending_video_request_id,
                old_publish_done_stream_count + 1,
            )
            .await;
        }
        reuse_alias_rx
            .await
            .expect("テストから同じ alias の PUBLISH の送信指示が届くこと");
        let new_video_request_id = send_subscribe_tracks_publish(
            &mut peer,
            b"video",
            pending_alias,
            tracks_request_id,
            TrackProperties::new(),
        )
        .await;
        finish_old_rx
            .await
            .expect("テストから旧 stream の終端指示が届くこと");
        old_stream
            .finish()
            .await
            .expect("旧映像の subgroup stream を FIN できること");
        let response = peer
            .recv_response(new_video_request_id)
            .await
            .expect("同じ alias の新しい video PUBLISH への応答を読めること");
        assert!(
            matches!(response, ControlMessage::RequestOk(_)),
            "掃除後に受理した同じ alias の video PUBLISH が PUBLISH_OK になること: {response:?}"
        );
        send_video_subgroup_stream(&mut peer, pending_alias, 2, 0, 180_000, &keyframe).await;
        peer.recv_close_code()
            .await
            .expect("shutdown の CONNECTION_CLOSE を観測できること")
    });

    wait_for_log(
        &mut run_logs,
        &format!("stream_count={old_publish_done_stream_count}"),
    )
    .await;
    new_publish_tx
        .send(())
        .expect("新しい PUBLISH の送信を指示できること");
    wait_for_log(&mut run_logs, &format!("alias={pending_alias}, kind=Video")).await;
    send_pending_stream_tx
        .send(())
        .expect("待機中 alias の stream の送信を指示できること");
    wait_for_log(
        &mut run_logs,
        &format!(
            "Waiting for the pending PUBLISH handoff to complete before processing the stream: alias={pending_alias}"
        ),
    )
    .await;
    terminate_pending_tx
        .send(())
        .expect("待機中の PUBLISH の終端を指示できること");
    wait_for_log(
        &mut run_logs,
        &format!("Canceled the pending PUBLISH handoff: kind=Video, alias={pending_alias}"),
    )
    .await;
    wait_for_log(
        &mut run_logs,
        &format!(
            "Discarding the stream because the pending PUBLISH handoff was canceled: alias={pending_alias}"
        ),
    )
    .await;
    reuse_alias_tx
        .send(())
        .expect("同じ alias の PUBLISH の送信を指示できること");
    wait_for_log(&mut run_logs, &format!("alias={pending_alias}, kind=Video")).await;
    finish_old_tx
        .send(())
        .expect("旧 stream の終端を指示できること");
    let video = pipeline.next_video().await;
    assert_eq!(
        video.width, 64,
        "掃除後に同じ alias で受理した新しい PUBLISH の映像が復号されること"
    );
    assert_eq!(
        video.timestamp_us,
        Some(2_000_000),
        "新しい Group の映像が再生されること"
    );
    pipeline.finish().await.expect("run が正常終了すること");
    assert_eq!(
        peer.await.expect("peer のタスクが panic しないこと"),
        0,
        "shutdown は NO_ERROR (0) で接続を閉じること"
    );
}

/// 待機中の新しい PUBLISH の PUBLISH_DONE が handoff の待機と alias を掃除すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cleans_up_a_pending_publish_after_publish_done() {
    run_with_timeout(run_cleans_up_a_pending_publish(2331, 2332, 61003, false)).await;
}

/// 待機中の新しい PUBLISH の request stream reset が handoff の待機と alias を掃除すること
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_cleans_up_a_pending_publish_after_request_stream_reset() {
    run_with_timeout(run_cleans_up_a_pending_publish(2341, 2342, 61005, true)).await;
}

/// Track Properties が変わった handoff で CMAF Header を解決し直し、新しい PUBLISH の
/// Object を実復号して録画できること
///
/// 旧 PUBLISH の VIDEO_CONFIG は track_ID 1 の CMAF Header、新しい PUBLISH の
/// VIDEO_CONFIG は track_ID 7 の CMAF Header にする。新しい PUBLISH の Object は
/// track_ID 7 で組み立てるため、初期化データを解決し直さないと Object を復号できない。
/// 復号された 2 フレームが録画にも含まれることを確かめる。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_reinitializes_a_handed_off_track_after_track_properties_change() {
    run_with_timeout(async {
        let mut run_logs = subscribe_run_logs();
        let mut server = TestPeerServer::start()
            .await
            .expect("テスト用サーバーを起動できること");
        let keyframe = encode_vp8_keyframe(64, 48);
        // 2 つの chunk を持つ fMP4 を作り、旧 PUBLISH に chunk 0、新しい PUBLISH に
        // chunk 1 を送る。chunk 1 の DTS は 3000 なので PTS が旧 PUBLISH と区別できる
        let (init, chunks) = build_init_and_multi_sample_chunks(
            shiguredo_mp4::TrackKind::Video,
            &vp8_sample_entry(),
            &[
                &[(true, keyframe.as_slice())],
                &[(true, keyframe.as_slice())],
            ],
        );
        // 新しい Track Properties の CMAF Header は track_ID を 7 に変える
        let changed_init = rewrite_moov(&init, |moov| {
            moov.trak_boxes[0].tkhd_box.track_id = 7;
            moov.mvex_box
                .as_mut()
                .expect("mvex があること")
                .trex_boxes[0]
                .track_id = 7;
        });
        let changed_chunk = rewrite_chunk_moof(&chunks[1], |moof| {
            moof.traf_boxes[0].tfhd_box.track_id = 7;
        });
        let catalog_json = br#"{"version":"draft-02","tracks":[{"name":"video","packaging":"cmaf","isLive":true,"role":"video","codec":"vp8","bitrate":500000,"width":64,"height":48,"framerate":30,"initRef":"init-video"}],"initDataList":[{"id":"init-video","type":"track-property","data":"0x0D"}]}"#
            .to_vec();
        let path = std::env::temp_dir().join(format!(
            "moq-sub-peer-handoff-reinit-{}.mp4",
            std::process::id()
        ));
        std::fs::remove_file(&path).ok();
        let mut config = test_audio_config(server.local_addr());
        config.subscribe_tracks = true;
        config.mp4 = Some(path.to_string_lossy().into_owned());
        let pipeline = RunningPipeline::start_with_config(config);
        let (new_publish_tx, new_publish_rx) = tokio::sync::oneshot::channel::<()>();
        let (finish_old_tx, finish_old_rx) = tokio::sync::oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let mut peer = server.accept().await.expect("接続を受理できること");
            peer.establish().await.expect("SETUP を交換できること");
            let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
            send_catalog_fill_fetch_stream(
                &mut peer,
                catalog.request_id,
                &[(
                    Location {
                        group_id: 0,
                        object_id: 0,
                    },
                    catalog_json,
                )],
            )
            .await;
            let tracks_request_id = accept_subscribe_tracks(&mut peer).await;
            let old_video_request_id = send_subscribe_tracks_publish(
                &mut peer,
                b"video",
                2351,
                tracks_request_id,
                track_properties_with_bytes(PROP_VIDEO_CONFIG, init),
            )
            .await;
            let response = peer
                .recv_response(old_video_request_id)
                .await
                .expect("旧 video PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "旧 video PUBLISH が PUBLISH_OK で受理されること: {response:?}"
            );
            let mut old_stream = send_cmaf_object_subgroup_stream_keep_open(
                &mut peer,
                2351,
                0,
                0,
                &chunks[0],
                false,
            )
            .await;
            send_publish_done_on_opened_request(&mut peer, old_video_request_id, 61006).await;
            new_publish_rx
                .await
                .expect("テストから新しい PUBLISH の送信指示が届くこと");
            let new_video_request_id = send_subscribe_tracks_publish(
                &mut peer,
                b"video",
                2352,
                tracks_request_id,
                track_properties_with_bytes(PROP_VIDEO_CONFIG, changed_init),
            )
            .await;
            finish_old_rx
                .await
                .expect("テストから旧 stream の終端指示が届くこと");
            old_stream
                .finish()
                .await
                .expect("旧映像の subgroup stream を FIN できること");
            let response = peer
                .recv_response(new_video_request_id)
                .await
                .expect("新 video PUBLISH への応答を読めること");
            assert!(
                matches!(response, ControlMessage::RequestOk(_)),
                "新 video PUBLISH が handoff で PUBLISH_OK になること: {response:?}"
            );
            send_cmaf_object_subgroup_stream(
                &mut peer,
                2352,
                1,
                0,
                &changed_chunk,
                false,
            )
            .await;
            peer.recv_close_code()
                .await
                .expect("shutdown の CONNECTION_CLOSE を観測できること")
        });

        let first = pipeline.next_video().await;
        assert_eq!(first.width, 64, "旧 PUBLISH の映像が復号されること");
        assert_eq!(first.timestamp_us, Some(0), "旧 PUBLISH の PTS が 0 であること");
        wait_for_log(&mut run_logs, "stream_count=61006").await;
        new_publish_tx
            .send(())
            .expect("新しい PUBLISH の送信を指示できること");
        wait_for_log(&mut run_logs, "alias=2352, kind=Video").await;
        finish_old_tx
            .send(())
            .expect("旧 stream の終端を指示できること");
        let second = pipeline.next_video().await;
        assert_eq!(
            second.width, 64,
            "Track Properties を解決し直して新しい PUBLISH の映像を復号すること"
        );
        assert_eq!(
            second.timestamp_us,
            Some(33_333),
            "新しい PUBLISH の chunk の DTS が PTS になること"
        );
        pipeline.finish().await.expect("run が正常終了すること");
        assert_eq!(
            recorded_track_kinds(&path),
            vec![
                shiguredo_mp4::TrackKind::Video,
                shiguredo_mp4::TrackKind::Video,
            ],
            "Track Properties 変更後の 2 フレームが録画に含まれること"
        );
        std::fs::remove_file(&path).ok();
        assert_eq!(
            peer.await.expect("peer のタスクが panic しないこと"),
            0,
            "shutdown は NO_ERROR (0) で接続を閉じること"
        );
    })
    .await;
}

mod catalog_auth_info_tests {
    use super::*;

    /// 映像・音声・SAP timeline と authInfo を持つテスト用カタログの JSON
    fn catalog_with_auth_info_json() -> Vec<u8> {
        br#"{"version":"draft-02","tracks":[{"name":"video","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":640,"height":480,"framerate":30,"authInfo":{"cat":"%cat%"}},{"name":"audio","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1"},{"name":"sap-timeline","packaging":"eventtimeline","isLive":true,"eventType":"org.ietf.moq.cmsf.sap","depends":["video"],"authInfo":{"cat":"%cat%"}}]}"#.to_vec()
    }

    /// 利用可能なトークンが無い authInfo を持つ映像 track を先頭に置いたカタログの JSON
    fn catalog_with_unusable_auth_info_json() -> Vec<u8> {
        br#"{"version":"draft-02","tracks":[{"name":"video-bad","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":640,"height":480,"framerate":30,"authInfo":{"privacy-pass":{"x":1}}},{"name":"video-good","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":640,"height":480,"framerate":30},{"name":"audio-bad","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1","authInfo":{"privacy-pass":{"x":1}}},{"name":"audio","packaging":"loc","isLive":true,"codec":"opus","bitrate":64000,"samplerate":48000,"channelConfig":"1"},{"name":"sap-bad","packaging":"eventtimeline","isLive":true,"eventType":"org.ietf.moq.cmsf.sap","depends":["video-good"],"authInfo":{"privacy-pass":{"x":1}}}]}"#.to_vec()
    }

    /// authInfo.cat を持つ映像 track だけの独立した MSF カタログの JSON
    fn video_catalog_json_with_auth_info() -> Vec<u8> {
        br#"{"version":"draft-02","tracks":[{"name":"video","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":640,"height":480,"framerate":30,"authInfo":{"cat":"%cat%"}}]}"#.to_vec()
    }

    /// authInfo が無い映像 track だけの独立した MSF カタログの JSON
    fn video_catalog_json_without_auth_info() -> Vec<u8> {
        br#"{"version":"draft-02","tracks":[{"name":"video","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000,"width":640,"height":480,"framerate":30}]}"#.to_vec()
    }

    /// 通常の per-track 購読経路で authInfo.cat のトークンを提示し、URL の cat_tokens を
    /// 自動付与しないこと
    ///
    /// fragment に 2 個の cat を置き、catalog の `%cat%` は先勝ちで AQID になる。
    /// URL の cat_tokens は AQID と `_-8` の 2 個だが、media の要求には AQID だけを載せる。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_uses_auth_info_tokens_for_media_requests() {
        run_with_timeout(async {
            let mut server = TestPeerServer::start()
                .await
                .expect("テスト用サーバーを起動できること");
            let fragment = "msf:moq-example--catalog&cat=AQID&cat=-_8";
            let mut config = test_audio_config(server.local_addr());
            config.url = moqt_url_with_fragment(server.local_addr(), fragment);
            let pipeline = RunningPipeline::start_with_config(config);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

            let peer = tokio::spawn(async move {
                let mut peer = server
                    .accept()
                    .await
                    .expect("client の接続を受理できること");
                peer.establish().await.expect("SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "catalog 購読は URL の cat_tokens を使うこと"
                );
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        catalog_with_auth_info_json(),
                    )],
                )
                .await;

                // 映像は authInfo.cat を持ち、Largest Object を指定して FETCH も発行させる
                let mut video_ok_parameters = MessageParameters::new();
                video_ok_parameters.set_largest_object(1, 0);
                let video = accept_subscription(&mut peer, 8, video_ok_parameters).await;
                assert_eq!(
                    video.track_name,
                    b"video".to_vec(),
                    "authInfo.cat を持つ映像 track を購読すること"
                );
                assert_eq!(
                    authorization_tokens(&video.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "映像の SUBSCRIBE は authInfo.cat のトークンだけを載せること"
                );
                peer.note_published_object(video.request_id, 1, 0)
                    .expect("映像の publish 済み Location を記録できること");
                let update = peer
                    .recv_request_stream_message(video.request_id)
                    .await
                    .expect("映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!("映像の request stream に REQUEST_UPDATE が届くこと: {update:?}");
                };
                assert_eq!(
                    authorization_tokens(&update.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "映像の REQUEST_UPDATE は authInfo.cat のトークンだけを載せること"
                );
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert_eq!(
                    authorization_tokens(&fetch.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "映像の FETCH は authInfo.cat のトークンだけを載せること"
                );
                peer.send_fetch_ok_with_parameters(
                    fetch.request_id,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .await
                .expect("FETCH_OK を返せること");

                // 音声は authInfo を持たないため、認可トークンを 1 つも載せない
                let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                assert_eq!(
                    audio.track_name,
                    b"audio".to_vec(),
                    "authInfo が無い音声 track を購読すること"
                );
                assert!(
                    authorization_tokens(&audio.parameters).is_empty(),
                    "authInfo が無い音声 track には認可トークンを付けないこと"
                );

                // SAP Type timeline も authInfo を確認し、選択したトークンを載せる
                let sap = accept_subscription(&mut peer, 10, MessageParameters::new()).await;
                assert_eq!(
                    sap.track_name,
                    b"sap-timeline".to_vec(),
                    "authInfo.cat を持つ SAP Type timeline track を購読すること"
                );
                assert_eq!(
                    authorization_tokens(&sap.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "SAP Type timeline の SUBSCRIBE は authInfo.cat のトークンだけを載せること"
                );
                ready_tx.send(()).expect("テストへ準備完了を通知できること");
                peer.recv_close_code()
                    .await
                    .expect("shutdown の CONNECTION_CLOSE を観測できること")
            });

            ready_rx.await.expect("peer の準備が完了すること");
            pipeline.finish().await.expect("run が正常終了すること");
            assert_eq!(
                peer.await.expect("peer のタスクが panic しないこと"),
                0,
                "shutdown は NO_ERROR (0) で接続を閉じること"
            );
        })
        .await;
    }

    /// authInfo に利用可能なトークンが無い video / audio / SAP timeline track を
    /// 購読せず、media track は次の候補へ進むこと
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_skips_a_track_without_usable_auth_info() {
        run_with_timeout(async {
            let mut run_logs = subscribe_run_logs();
            let mut server = TestPeerServer::start()
                .await
                .expect("テスト用サーバーを起動できること");
            let mut config = test_audio_config(server.local_addr());
            config.url = moqt_url_with_fragment(
                server.local_addr(),
                "msf:moq-example--catalog&cat=AQID",
            );
            let pipeline = RunningPipeline::start_with_config(config);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

            let peer = tokio::spawn(async move {
                let mut peer = server
                    .accept()
                    .await
                    .expect("client の接続を受理できること");
                peer.establish().await.expect("SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        catalog_with_unusable_auth_info_json(),
                    )],
                )
                .await;
                let video = accept_subscription(&mut peer, 8, MessageParameters::new()).await;
                assert_eq!(
                    video.track_name,
                    b"video-good".to_vec(),
                    "利用可能なトークンが無い track を飛ばして次の候補を購読すること"
                );
                assert!(
                    authorization_tokens(&video.parameters).is_empty(),
                    "authInfo が無い映像 track には認可トークンを付けないこと"
                );
                let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                assert_eq!(
                    audio.track_name,
                    b"audio".to_vec(),
                    "authInfo が無い音声 track を購読すること"
                );
                assert!(
                    authorization_tokens(&audio.parameters).is_empty(),
                    "authInfo が無い音声 track には認可トークンを付けないこと"
                );
                ready_tx.send(()).expect("テストへ準備完了を通知できること");
                peer.recv_close_code()
                    .await
                    .expect("shutdown の CONNECTION_CLOSE を観測できること")
            });

            wait_for_log(
                &mut run_logs,
                "Not subscribing to the video track \"video-bad\": no usable authInfo token is available",
            )
            .await;
            wait_for_log(
                &mut run_logs,
                "Not subscribing to the audio track \"audio-bad\": no usable authInfo token is available",
            )
            .await;
            wait_for_log(
                &mut run_logs,
                "Not subscribing to the SAP type timeline track \"sap-bad\": no usable authInfo token is available",
            )
            .await;
            ready_rx.await.expect("peer の準備が完了すること");
            pipeline.finish().await.expect("run が正常終了すること");
            assert_eq!(
                peer.await.expect("peer のタスクが panic しないこと"),
                0,
                "shutdown は NO_ERROR (0) で接続を閉じること"
            );
        })
        .await;
    }

    /// authInfo が無い media track の SUBSCRIBE / FETCH / REQUEST_UPDATE には
    /// 認可トークンを 1 つも付けないこと
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_does_not_attach_tokens_to_auth_info_free_media_requests() {
        run_with_timeout(async {
            let mut server = TestPeerServer::start()
                .await
                .expect("テスト用サーバーを起動できること");
            let fragment = "msf:moq-example--catalog&cat=AQID&cat=-_8";
            let mut config = test_audio_config(server.local_addr());
            config.url = moqt_url_with_fragment(server.local_addr(), fragment);
            let pipeline = RunningPipeline::start_with_config(config);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

            let peer = tokio::spawn(async move {
                let mut peer = server
                    .accept()
                    .await
                    .expect("client の接続を受理できること");
                peer.establish().await.expect("SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "catalog 購読は URL の cat_tokens を使うこと"
                );
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        video_and_audio_catalog_json(640, 480),
                    )],
                )
                .await;
                let mut video_ok_parameters = MessageParameters::new();
                video_ok_parameters.set_largest_object(1, 0);
                let video = accept_subscription(&mut peer, 8, video_ok_parameters).await;
                assert_eq!(
                    video.track_name,
                    b"video".to_vec(),
                    "authInfo が無い映像 track を購読すること"
                );
                assert!(
                    authorization_tokens(&video.parameters).is_empty(),
                    "authInfo が無い映像 track の SUBSCRIBE には認可トークンを付けないこと"
                );
                peer.note_published_object(video.request_id, 1, 0)
                    .expect("映像の publish 済み Location を記録できること");
                let update = peer
                    .recv_request_stream_message(video.request_id)
                    .await
                    .expect("映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!("映像の request stream に REQUEST_UPDATE が届くこと: {update:?}");
                };
                assert!(
                    authorization_tokens(&update.parameters).is_empty(),
                    "authInfo が無い映像 track の REQUEST_UPDATE には認可トークンを付けないこと"
                );
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert!(
                    authorization_tokens(&fetch.parameters).is_empty(),
                    "authInfo が無い映像 track の FETCH には認可トークンを付けないこと"
                );
                peer.send_fetch_ok_with_parameters(
                    fetch.request_id,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .await
                .expect("FETCH_OK を返せること");
                let audio = accept_subscription(&mut peer, 9, MessageParameters::new()).await;
                assert_eq!(
                    audio.track_name,
                    b"audio".to_vec(),
                    "authInfo が無い音声 track を購読すること"
                );
                assert!(
                    authorization_tokens(&audio.parameters).is_empty(),
                    "authInfo が無い音声 track の SUBSCRIBE には認可トークンを付けないこと"
                );
                ready_tx.send(()).expect("テストへ準備完了を通知できること");
                peer.recv_close_code()
                    .await
                    .expect("shutdown の CONNECTION_CLOSE を観測できること")
            });

            ready_rx.await.expect("peer の準備が完了すること");
            pipeline.finish().await.expect("run が正常終了すること");
            assert_eq!(
                peer.await.expect("peer のタスクが panic しないこと"),
                0,
                "shutdown は NO_ERROR (0) で接続を閉じること"
            );
        })
        .await;
    }

    /// 映像の request stream GOAWAY で再発行した SUBSCRIBE / FETCH / REQUEST_UPDATE に
    /// 選択済みの認可トークンを使うこと
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_reissues_the_video_request_stream_with_auth_info_tokens() {
        run_with_timeout(async {
            let mut server = TestPeerServer::start()
                .await
                .expect("テスト用サーバーを起動できること");
            let fragment = "msf:moq-example--catalog&cat=AQID&cat=-_8";
            let mut config = test_audio_config(server.local_addr());
            config.url = moqt_url_with_fragment(server.local_addr(), fragment);
            let pipeline = RunningPipeline::start_with_config(config);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

            let peer = tokio::spawn(async move {
                let mut peer = server
                    .accept()
                    .await
                    .expect("client の接続を受理できること");
                peer.establish().await.expect("SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "catalog 購読は URL の cat_tokens を使うこと"
                );
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        video_catalog_json_with_auth_info(),
                    )],
                )
                .await;
                let mut video_ok_parameters = MessageParameters::new();
                video_ok_parameters.set_largest_object(1, 0);
                let video = accept_subscription(&mut peer, 8, video_ok_parameters.clone()).await;
                assert_eq!(
                    video.track_name,
                    b"video".to_vec(),
                    "authInfo.cat を持つ映像 track を購読すること"
                );
                assert_eq!(
                    authorization_tokens(&video.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "映像の SUBSCRIBE は authInfo.cat のトークンだけを載せること"
                );
                peer.note_published_object(video.request_id, 1, 0)
                    .expect("映像の publish 済み Location を記録できること");
                let update = peer
                    .recv_request_stream_message(video.request_id)
                    .await
                    .expect("映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!("映像の request stream に REQUEST_UPDATE が届くこと: {update:?}");
                };
                assert_eq!(
                    authorization_tokens(&update.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "映像の REQUEST_UPDATE は authInfo.cat のトークンだけを載せること"
                );
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert_eq!(
                    authorization_tokens(&fetch.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "映像の FETCH は authInfo.cat のトークンだけを載せること"
                );
                peer.send_fetch_ok_with_parameters(
                    fetch.request_id,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .await
                .expect("FETCH_OK を返せること");

                // 映像の request stream に GOAWAY を送り、request 単位移行を起こす
                peer.send_goaway_on_request_stream(video.request_id, Vec::new(), 5000)
                    .await
                    .expect("request stream に GOAWAY を送れること");
                let ended = tokio::time::timeout(
                    EVENT_WAIT_TIMEOUT,
                    peer.recv_request_stream_message(video.request_id),
                )
                .await
                .expect("旧映像 request stream が上限時間内に終端されること");
                match ended {
                    Ok(RequestStreamRead::Closed(RequestStreamEnd::Reset {
                        error_code, ..
                    })) => {
                        assert_eq!(
                            error_code,
                            Some(STREAM_CANCELLED),
                            "STOP_SENDING は CANCELLED で終端すること"
                        );
                    }
                    Ok(other) => {
                        panic!("旧映像 request stream が RESET で終端されること: {other:?}")
                    }
                    Err(error) => {
                        panic!("旧映像 request stream を読めること: {error}")
                    }
                }

                // 同じ session に再購読され、FETCH も再発行される
                let reissued = accept_subscription(&mut peer, 9, video_ok_parameters).await;
                assert_eq!(
                    reissued.track_name,
                    b"video".to_vec(),
                    "再発行した映像の購読が届くこと"
                );
                assert_eq!(
                    authorization_tokens(&reissued.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "再発行した映像の SUBSCRIBE も選択済みのトークンを使うこと"
                );
                peer.note_published_object(reissued.request_id, 1, 0)
                    .expect("再発行した映像の publish 済み Location を記録できること");
                let update = peer
                    .recv_request_stream_message(reissued.request_id)
                    .await
                    .expect("再発行した映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!(
                        "再発行した映像の request stream に REQUEST_UPDATE が届くこと: {update:?}"
                    );
                };
                assert_eq!(
                    authorization_tokens(&update.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "再発行した映像の REQUEST_UPDATE も選択済みのトークンを使うこと"
                );
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("再発行した映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!(
                        "再発行した映像の FETCH が request stream の先頭に届くこと: {message:?}"
                    );
                };
                assert_eq!(
                    authorization_tokens(&fetch.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "再発行した映像の FETCH も選択済みのトークンを使うこと"
                );
                peer.send_fetch_ok_with_parameters(
                    fetch.request_id,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .await
                .expect("再発行した FETCH_OK を返せること");
                ready_tx.send(()).expect("テストへ準備完了を通知できること");
                peer.recv_close_code()
                    .await
                    .expect("shutdown の CONNECTION_CLOSE を観測できること")
            });

            ready_rx.await.expect("peer の準備が完了すること");
            pipeline.finish().await.expect("run が正常終了すること");
            assert_eq!(
                peer.await.expect("peer のタスクが panic しないこと"),
                0,
                "shutdown は NO_ERROR (0) で接続を閉じること"
            );
        })
        .await;
    }

    /// 映像の FETCH request stream の GOAWAY で、同じ session に FETCH を再発行し、
    /// 選択済みの認可トークンを使うこと
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_reissues_a_fetch_in_the_same_session_with_auth_info_tokens() {
        run_with_timeout(async {
            let mut server = TestPeerServer::start()
                .await
                .expect("テスト用サーバーを起動できること");
            let fragment = "msf:moq-example--catalog&cat=AQID&cat=-_8";
            let mut config = test_audio_config(server.local_addr());
            config.url = moqt_url_with_fragment(server.local_addr(), fragment);
            let pipeline = RunningPipeline::start_with_config(config);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

            let peer = tokio::spawn(async move {
                let mut peer = server
                    .accept()
                    .await
                    .expect("client の接続を受理できること");
                peer.establish().await.expect("SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "catalog 購読は URL の cat_tokens を使うこと"
                );
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        video_catalog_json_with_auth_info(),
                    )],
                )
                .await;
                let mut video_ok_parameters = MessageParameters::new();
                video_ok_parameters.set_largest_object(1, 0);
                let video = accept_subscription(&mut peer, 8, video_ok_parameters).await;
                assert_eq!(
                    authorization_tokens(&video.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "映像の SUBSCRIBE は authInfo.cat のトークンだけを載せること"
                );
                peer.note_published_object(video.request_id, 1, 0)
                    .expect("映像の publish 済み Location を記録できること");
                let update = peer
                    .recv_request_stream_message(video.request_id)
                    .await
                    .expect("映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!("映像の request stream に REQUEST_UPDATE が届くこと: {update:?}");
                };
                assert_eq!(
                    authorization_tokens(&update.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "映像の REQUEST_UPDATE は authInfo.cat のトークンだけを載せること"
                );
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert_eq!(
                    authorization_tokens(&fetch.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "映像の FETCH は authInfo.cat のトークンだけを載せること"
                );
                peer.send_fetch_ok_with_parameters(
                    fetch.request_id,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .await
                .expect("FETCH_OK を返せること");

                // FETCH の request stream に空 URI の GOAWAY を送り、同じ session で
                // 再発行させる
                peer.send_goaway_on_request_stream(fetch.request_id, Vec::new(), 5000)
                    .await
                    .expect("FETCH の request stream に GOAWAY を送れること");
                let ended = tokio::time::timeout(
                    EVENT_WAIT_TIMEOUT,
                    peer.recv_request_stream_message(fetch.request_id),
                )
                .await
                .expect("旧 FETCH request stream が上限時間内に終端されること");
                match ended {
                    Ok(RequestStreamRead::Closed(RequestStreamEnd::Reset {
                        error_code, ..
                    })) => {
                        assert_eq!(
                            error_code,
                            Some(STREAM_CANCELLED),
                            "STOP_SENDING は CANCELLED で終端すること"
                        );
                    }
                    Ok(other) => {
                        panic!("旧 FETCH request stream が RESET で終端されること: {other:?}")
                    }
                    Err(error) => {
                        panic!("旧 FETCH request stream を読めること: {error}")
                    }
                }
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("再発行した FETCH を受理できること");
                let ControlMessage::Fetch(reissued) = message else {
                    panic!("再発行した FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert_eq!(
                    authorization_tokens(&reissued.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "再発行した FETCH も選択済みの認可トークンを使うこと"
                );
                peer.send_fetch_ok_with_parameters(
                    reissued.request_id,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .await
                .expect("再発行した FETCH_OK を返せること");
                ready_tx.send(()).expect("テストへ準備完了を通知できること");
                peer.recv_close_code()
                    .await
                    .expect("shutdown の CONNECTION_CLOSE を観測できること")
            });

            ready_rx.await.expect("peer の準備が完了すること");
            pipeline.finish().await.expect("run が正常終了すること");
            assert_eq!(
                peer.await.expect("peer のタスクが panic しないこと"),
                0,
                "shutdown は NO_ERROR (0) で接続を閉じること"
            );
        })
        .await;
    }

    /// 映像の control GOAWAY で同じ origin の新しい session へ移行したとき、再発行した
    /// SUBSCRIBE / FETCH / REQUEST_UPDATE に選択済みの認可トークンを使うこと
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_migrates_the_video_session_to_the_same_origin_with_auth_info_tokens() {
        run_with_timeout(async {
            let mut server = TestPeerServer::start()
                .await
                .expect("テスト用サーバーを起動できること");
            let fragment = "msf:moq-example--catalog&cat=AQID&cat=-_8";
            let mut config = test_audio_config(server.local_addr());
            config.url = moqt_url_with_fragment(server.local_addr(), fragment);
            let pipeline = RunningPipeline::start_with_config(config);
            let (peer1_tx, peer1_rx) = tokio::sync::oneshot::channel();
            let (peer2_tx, peer2_rx) = tokio::sync::oneshot::channel();
            let accept_task = tokio::spawn(async move {
                let peer1 = server.accept().await.expect("移行元の接続を受理できること");
                if peer1_tx.send(peer1).is_err() {
                    panic!("peer1 をテストへ渡せない");
                }
                let peer2 = server.accept().await.expect("移行先の接続を受理できること");
                if peer2_tx.send(peer2).is_err() {
                    panic!("peer2 をテストへ渡せない");
                }
            });
            let mut peer1 = peer1_rx.await.expect("peer1 を受け取れること");
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

            let peer1_task = tokio::spawn(async move {
                peer1
                    .establish()
                    .await
                    .expect("移行元で SETUP を交換できること");
                let catalog = accept_subscription(&mut peer1, 7, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "移行元の catalog 購読は移行元 URL の cat_tokens を使うこと"
                );
                send_catalog_fill_fetch_stream(
                    &mut peer1,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        video_catalog_json_with_auth_info(),
                    )],
                )
                .await;
                let mut video_ok_parameters = MessageParameters::new();
                video_ok_parameters.set_largest_object(1, 0);
                let video = accept_subscription(&mut peer1, 8, video_ok_parameters).await;
                assert_eq!(
                    video.track_name,
                    b"video".to_vec(),
                    "authInfo.cat を持つ映像 track を購読すること"
                );
                assert_eq!(
                    authorization_tokens(&video.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "移行元の映像購読は authInfo.cat のトークンだけを載せること"
                );
                peer1
                    .note_published_object(video.request_id, 1, 0)
                    .expect("移行元の映像の publish 済み Location を記録できること");
                let update = peer1
                    .recv_request_stream_message(video.request_id)
                    .await
                    .expect("移行元の映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!("移行元の映像 request stream に REQUEST_UPDATE が届くこと: {update:?}");
                };
                assert_eq!(
                    authorization_tokens(&update.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "移行元の映像の REQUEST_UPDATE は authInfo.cat のトークンだけを載せること"
                );
                let message = peer1
                    .recv_request_start()
                    .await
                    .expect("移行元の映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("移行元の映像の FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert_eq!(
                    authorization_tokens(&fetch.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "移行元の映像の FETCH は authInfo.cat のトークンだけを載せること"
                );
                peer1
                    .send_fetch_ok_with_parameters(
                        fetch.request_id,
                        MessageParameters::new(),
                        TrackProperties::new(),
                    )
                    .await
                    .expect("移行元の FETCH_OK を返せること");
                peer1
                    .send_goaway(Vec::new(), 5000)
                    .await
                    .expect("現在と同じ URL を指す GOAWAY を送れること");
                peer1
                    .recv_close_code()
                    .await
                    .expect("旧 session の終了コードを観測できること")
            });

            let mut peer2 = peer2_rx.await.expect("peer2 を受け取れること");
            let peer2_task = tokio::spawn(async move {
                peer2
                    .establish()
                    .await
                    .expect("移行先で SETUP を交換できること");
                let catalog = accept_subscription(&mut peer2, 21, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "同一 origin への移行先の catalog 購読は URL の cat_tokens を使うこと"
                );
                let mut video_ok_parameters = MessageParameters::new();
                video_ok_parameters.set_largest_object(1, 0);
                let video = accept_subscription(&mut peer2, 22, video_ok_parameters).await;
                assert_eq!(
                    video.track_name,
                    b"video".to_vec(),
                    "同一 origin への移行先の再購読は選択済みの映像 track を使うこと"
                );
                assert_eq!(
                    authorization_tokens(&video.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "同一 origin への移行先の映像購読は選択済みの認可トークンを使うこと"
                );
                peer2
                    .note_published_object(video.request_id, 1, 0)
                    .expect("移行先の映像の publish 済み Location を記録できること");
                let update = peer2
                    .recv_request_stream_message(video.request_id)
                    .await
                    .expect("移行先の映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!("移行先の映像 request stream に REQUEST_UPDATE が届くこと: {update:?}");
                };
                assert_eq!(
                    authorization_tokens(&update.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "同一 origin への移行先の REQUEST_UPDATE も選択済みのトークンを使うこと"
                );
                let message = peer2
                    .recv_request_start()
                    .await
                    .expect("移行先の映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("移行先の映像の FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert_eq!(
                    authorization_tokens(&fetch.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "同一 origin への移行先の FETCH も選択済みのトークンを使うこと"
                );
                peer2
                    .send_fetch_ok_with_parameters(
                        fetch.request_id,
                        MessageParameters::new(),
                        TrackProperties::new(),
                    )
                    .await
                    .expect("移行先の FETCH_OK を返せること");
                ready_tx.send(()).expect("テストへ準備完了を通知できること");
                peer2
                    .recv_close_code()
                    .await
                    .expect("移行先の CONNECTION_CLOSE を観測できること")
            });

            ready_rx.await.expect("peer2 の準備が完了すること");
            assert_eq!(
                tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer1_task)
                    .await
                    .expect("旧 session の close が上限時間内に完了すること")
                    .expect("peer1 のタスクが panic しないこと"),
                0,
                "旧 session は NO_ERROR (0) で閉じること"
            );
            pipeline.finish().await.expect("run が正常終了すること");
            assert_eq!(
                tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer2_task)
                    .await
                    .expect("移行先の peer が上限時間内に終了すること")
                    .expect("peer2 のタスクが panic しないこと"),
                0,
                "移行先の session は NO_ERROR (0) で閉じること"
            );
            accept_task.await.expect("accept タスクが panic しないこと");
        })
        .await;
    }

    /// authInfo が無い映像 track を別 origin へ移行しても、選択済みトークンも
    /// 移行先 URL の cat_tokens も再発行に付けないこと
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_migrates_the_video_session_without_auth_info_tokens() {
        run_with_timeout(async {
            let mut server1 = TestPeerServer::start()
                .await
                .expect("移行元のサーバーを起動できること");
            let mut server2 = TestPeerServer::start()
                .await
                .expect("移行先のサーバーを起動できること");
            let initial_fragment = "msf:moq-example--catalog&cat=AQID&cat=-_8";
            let migration_fragment = "msf:moq-example--catalog&cat=BAUG&cat=-_8";
            let peer2_uri = new_session_uri_with_fragment(server2.local_addr(), migration_fragment);
            let mut config = test_audio_config(server1.local_addr());
            config.url = moqt_url_with_fragment(server1.local_addr(), initial_fragment);
            let pipeline = RunningPipeline::start_with_config(config);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

            let peer2 = tokio::spawn(async move {
                let mut peer = server2
                    .accept()
                    .await
                    .expect("移行先の接続を受理できること");
                peer.establish()
                    .await
                    .expect("移行先で SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 21, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "移行先の catalog 購読は移行先 URL の cat_tokens を使うこと"
                );
                let mut video_ok_parameters = MessageParameters::new();
                video_ok_parameters.set_largest_object(1, 0);
                let video = accept_subscription(&mut peer, 22, video_ok_parameters).await;
                assert_eq!(
                    video.track_name,
                    b"video".to_vec(),
                    "移行先の再購読は選択済みの映像 track を使うこと"
                );
                assert!(
                    authorization_tokens(&video.parameters).is_empty(),
                    "authInfo が無い映像 track には別 origin への移行でも移行先 URL の cat_tokens を付けないこと"
                );
                peer.note_published_object(video.request_id, 1, 0)
                    .expect("移行先の映像の publish 済み Location を記録できること");
                let update = peer
                    .recv_request_stream_message(video.request_id)
                    .await
                    .expect("移行先の映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!("移行先の映像 request stream に REQUEST_UPDATE が届くこと: {update:?}");
                };
                assert!(
                    authorization_tokens(&update.parameters).is_empty(),
                    "authInfo が無い映像 track の REQUEST_UPDATE には移行先 URL の cat_tokens も付けないこと"
                );
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("移行先の映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("移行先の映像の FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert!(
                    authorization_tokens(&fetch.parameters).is_empty(),
                    "authInfo が無い映像 track の FETCH には移行先 URL の cat_tokens も付けないこと"
                );
                peer.send_fetch_ok_with_parameters(
                    fetch.request_id,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .await
                .expect("移行先の FETCH_OK を返せること");
                ready_tx.send(()).expect("テストへ準備完了を通知できること");
                peer.recv_close_code()
                    .await
                    .expect("移行先の CONNECTION_CLOSE を観測できること")
            });

            let peer1 = tokio::spawn(async move {
                let mut peer = server1
                    .accept()
                    .await
                    .expect("移行元の接続を受理できること");
                peer.establish()
                    .await
                    .expect("移行元で SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "移行元の catalog 購読は移行元 URL の cat_tokens を使うこと"
                );
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        video_catalog_json_without_auth_info(),
                    )],
                )
                .await;
                let mut video_ok_parameters = MessageParameters::new();
                video_ok_parameters.set_largest_object(1, 0);
                let video = accept_subscription(&mut peer, 8, video_ok_parameters).await;
                assert_eq!(
                    video.track_name,
                    b"video".to_vec(),
                    "authInfo が無い映像 track を購読すること"
                );
                assert!(
                    authorization_tokens(&video.parameters).is_empty(),
                    "authInfo が無い映像 track の SUBSCRIBE には認可トークンを付けないこと"
                );
                peer.note_published_object(video.request_id, 1, 0)
                    .expect("移行元の映像の publish 済み Location を記録できること");
                let update = peer
                    .recv_request_stream_message(video.request_id)
                    .await
                    .expect("移行元の映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!("移行元の映像 request stream に REQUEST_UPDATE が届くこと: {update:?}");
                };
                assert!(
                    authorization_tokens(&update.parameters).is_empty(),
                    "authInfo が無い映像 track の REQUEST_UPDATE には認可トークンを付けないこと"
                );
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("移行元の映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("移行元の映像の FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert!(
                    authorization_tokens(&fetch.parameters).is_empty(),
                    "authInfo が無い映像 track の FETCH には認可トークンを付けないこと"
                );
                peer.send_fetch_ok_with_parameters(
                    fetch.request_id,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .await
                .expect("移行元の FETCH_OK を返せること");
                peer.send_goaway(peer2_uri, 5000)
                    .await
                    .expect("移行先を指す GOAWAY を送れること");
                peer.recv_close_code()
                    .await
                    .expect("旧 session の終了コードを観測できること")
            });

            ready_rx.await.expect("peer2 の準備が完了すること");
            assert_eq!(
                tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer1)
                    .await
                    .expect("旧 session の close が上限時間内に完了すること")
                    .expect("peer1 のタスクが panic しないこと"),
                0,
                "旧 session は NO_ERROR (0) で閉じること"
            );
            pipeline.finish().await.expect("run が正常終了すること");
            assert_eq!(
                tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer2)
                    .await
                    .expect("移行先の peer が上限時間内に終了すること")
                    .expect("peer2 のタスクが panic しないこと"),
                0,
                "移行先の session は NO_ERROR (0) で閉じること"
            );
        })
        .await;
    }

    /// 映像の control GOAWAY で別 origin へ移行したとき、再発行した SUBSCRIBE / FETCH /
    /// REQUEST_UPDATE に選択済みの認可トークンを送らず、移行先 URL の cat_tokens を使うこと
    ///
    /// 移行先 session で request stream GOAWAY を受けた再発行も、旧 origin の選択済み
    /// トークンを送らず、移行先 URL の cat_tokens を使う。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_migrates_the_video_session_with_auth_info_tokens() {
        run_with_timeout(async {
            let mut server1 = TestPeerServer::start()
                .await
                .expect("移行元のサーバーを起動できること");
            let mut server2 = TestPeerServer::start()
                .await
                .expect("移行先のサーバーを起動できること");
            let initial_fragment = "msf:moq-example--catalog&cat=AQID&cat=-_8";
            let migration_fragment = "msf:moq-example--catalog&cat=BAUG&cat=-_8";
            let peer2_uri = new_session_uri_with_fragment(server2.local_addr(), migration_fragment);
            let mut config = test_audio_config(server1.local_addr());
            config.url = moqt_url_with_fragment(server1.local_addr(), initial_fragment);
            let pipeline = RunningPipeline::start_with_config(config);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

            let peer2 = tokio::spawn(async move {
                let mut peer = server2
                    .accept()
                    .await
                    .expect("移行先の接続を受理できること");
                peer.establish()
                    .await
                    .expect("移行先で SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 21, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "移行先の catalog 購読は移行先 URL の cat_tokens を使うこと"
                );
                let mut video_ok_parameters = MessageParameters::new();
                video_ok_parameters.set_largest_object(1, 0);
                let video = accept_subscription(&mut peer, 22, video_ok_parameters).await;
                assert_eq!(
                    video.track_name,
                    b"video".to_vec(),
                    "移行先の再購読は選択済みの映像 track を使うこと"
                );
                assert_eq!(
                    authorization_tokens(&video.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "別 origin への移行では選択済みトークンを送らず、移行先 URL の cat_tokens を使うこと"
                );
                peer.note_published_object(video.request_id, 1, 0)
                    .expect("移行先の映像の publish 済み Location を記録できること");
                let update = peer
                    .recv_request_stream_message(video.request_id)
                    .await
                    .expect("移行先の映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!("移行先の映像 request stream に REQUEST_UPDATE が届くこと: {update:?}");
                };
                assert_eq!(
                    authorization_tokens(&update.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "移行先の映像の REQUEST_UPDATE も移行先 URL の cat_tokens を使うこと"
                );
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("移行先の映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("移行先の映像の FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert_eq!(
                    authorization_tokens(&fetch.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "移行先の映像の FETCH も移行先 URL の cat_tokens を使うこと"
                );
                peer.send_fetch_ok_with_parameters(
                    fetch.request_id,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .await
                .expect("移行先の FETCH_OK を返せること");

                // 移行先 session で request stream GOAWAY を起こし、再購読 plan が
                // 移行先 URL の cat_tokens を使う指定へ更新されていることを確認する
                peer.send_goaway_on_request_stream(video.request_id, Vec::new(), 5000)
                    .await
                    .expect("移行先の映像 request stream に GOAWAY を送れること");
                let ended = tokio::time::timeout(
                    EVENT_WAIT_TIMEOUT,
                    peer.recv_request_stream_message(video.request_id),
                )
                .await
                .expect("旧映像 request stream が上限時間内に終端されること");
                match ended {
                    Ok(RequestStreamRead::Closed(RequestStreamEnd::Reset {
                        error_code, ..
                    })) => {
                        assert_eq!(
                            error_code,
                            Some(STREAM_CANCELLED),
                            "STOP_SENDING は CANCELLED で終端すること"
                        );
                    }
                    Ok(other) => {
                        panic!("旧映像 request stream が RESET で終端されること: {other:?}")
                    }
                    Err(error) => {
                        panic!("旧映像 request stream を読めること: {error}")
                    }
                }
                let mut reissue_ok_parameters = MessageParameters::new();
                reissue_ok_parameters.set_largest_object(1, 0);
                let reissued = accept_subscription(&mut peer, 23, reissue_ok_parameters).await;
                assert_eq!(
                    reissued.track_name,
                    b"video".to_vec(),
                    "再発行した映像の購読が届くこと"
                );
                assert_eq!(
                    authorization_tokens(&reissued.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "別 origin への移行後の再発行も移行先 URL の cat_tokens を使うこと"
                );
                peer.note_published_object(reissued.request_id, 1, 0)
                    .expect("再発行した映像の publish 済み Location を記録できること");
                let update = peer
                    .recv_request_stream_message(reissued.request_id)
                    .await
                    .expect("再発行した映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!("再発行した映像の request stream に REQUEST_UPDATE が届くこと: {update:?}");
                };
                assert_eq!(
                    authorization_tokens(&update.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "別 origin への移行後の REQUEST_UPDATE も移行先 URL の cat_tokens を使うこと"
                );
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("再発行した映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("再発行した映像の FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert_eq!(
                    authorization_tokens(&fetch.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x04, 0x05, 0x06]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "別 origin への移行後の FETCH も移行先 URL の cat_tokens を使うこと"
                );
                peer.send_fetch_ok_with_parameters(
                    fetch.request_id,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .await
                .expect("再発行した FETCH_OK を返せること");
                ready_tx.send(()).expect("テストへ準備完了を通知できること");
                peer.recv_close_code()
                    .await
                    .expect("移行先の CONNECTION_CLOSE を観測できること")
            });

            let peer1 = tokio::spawn(async move {
                let mut peer = server1
                    .accept()
                    .await
                    .expect("移行元の接続を受理できること");
                peer.establish()
                    .await
                    .expect("移行元で SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "移行元の catalog 購読は移行元 URL の cat_tokens を使うこと"
                );
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        video_catalog_json_with_auth_info(),
                    )],
                )
                .await;
                let mut video_ok_parameters = MessageParameters::new();
                video_ok_parameters.set_largest_object(1, 0);
                let video = accept_subscription(&mut peer, 8, video_ok_parameters).await;
                assert_eq!(
                    video.track_name,
                    b"video".to_vec(),
                    "authInfo.cat を持つ映像 track を購読すること"
                );
                assert_eq!(
                    authorization_tokens(&video.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "移行元の映像購読は authInfo.cat のトークンだけを載せること"
                );
                peer.note_published_object(video.request_id, 1, 0)
                    .expect("移行元の映像の publish 済み Location を記録できること");
                let update = peer
                    .recv_request_stream_message(video.request_id)
                    .await
                    .expect("移行元の映像の REQUEST_UPDATE を読めること");
                let RequestStreamRead::Message(ControlMessage::RequestUpdate(update)) = update
                else {
                    panic!("移行元の映像 request stream に REQUEST_UPDATE が届くこと: {update:?}");
                };
                assert_eq!(
                    authorization_tokens(&update.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "移行元の映像の REQUEST_UPDATE は authInfo.cat のトークンだけを載せること"
                );
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("移行元の映像の FETCH を受理できること");
                let ControlMessage::Fetch(fetch) = message else {
                    panic!("移行元の映像の FETCH が request stream の先頭に届くこと: {message:?}");
                };
                assert_eq!(
                    authorization_tokens(&fetch.parameters),
                    vec![AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03])],
                    "移行元の映像の FETCH は authInfo.cat のトークンだけを載せること"
                );
                peer.send_fetch_ok_with_parameters(
                    fetch.request_id,
                    MessageParameters::new(),
                    TrackProperties::new(),
                )
                .await
                .expect("移行元の FETCH_OK を返せること");
                peer.send_goaway(peer2_uri, 5000)
                    .await
                    .expect("移行先を指す GOAWAY を送れること");
                peer.recv_close_code()
                    .await
                    .expect("旧 session の終了コードを観測できること")
            });

            ready_rx.await.expect("peer2 の準備が完了すること");
            assert_eq!(
                tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer1)
                    .await
                    .expect("旧 session の close が上限時間内に完了すること")
                    .expect("peer1 のタスクが panic しないこと"),
                0,
                "旧 session は NO_ERROR (0) で閉じること"
            );
            pipeline.finish().await.expect("run が正常終了すること");
            assert_eq!(
                tokio::time::timeout(EVENT_WAIT_TIMEOUT, peer2)
                    .await
                    .expect("移行先の peer が上限時間内に終了すること")
                    .expect("peer2 のタスクが panic しないこと"),
                0,
                "移行先の session は NO_ERROR (0) で閉じること"
            );
        })
        .await;
    }

    /// `--subscribe-tracks` モードのフォールバックは既存 API の挙動を維持し、URL の
    /// cat_tokens を使うこと
    ///
    /// `authInfo` が利用不可の track も購読対象から外さず、URL の `cat_tokens` で
    /// 購読する。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_uses_url_cat_tokens_on_subscribe_tracks_fallback() {
        run_with_timeout(async {
            let mut server = TestPeerServer::start()
                .await
                .expect("テスト用サーバーを起動できること");
            let fragment = "msf:moq-example--catalog&cat=AQID&cat=-_8";
            let mut config = test_audio_config(server.local_addr());
            config.url = moqt_url_with_fragment(server.local_addr(), fragment);
            config.subscribe_tracks = true;
            let pipeline = RunningPipeline::start_with_config(config);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();

            let peer = tokio::spawn(async move {
                let mut peer = server
                    .accept()
                    .await
                    .expect("client の接続を受理できること");
                peer.establish().await.expect("SETUP を交換できること");
                let catalog = accept_subscription(&mut peer, 7, MessageParameters::new()).await;
                assert_eq!(
                    authorization_tokens(&catalog.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "catalog 購読は URL の cat_tokens を使うこと"
                );
                send_catalog_fill_fetch_stream(
                    &mut peer,
                    catalog.request_id,
                    &[(
                        Location {
                            group_id: 0,
                            object_id: 0,
                        },
                        catalog_with_unusable_auth_info_for_subscribe_tracks_json(),
                    )],
                )
                .await;
                let message = peer
                    .recv_request_start()
                    .await
                    .expect("SUBSCRIBE_TRACKS を受理できること");
                let ControlMessage::SubscribeTracks(tracks) = message else {
                    panic!("SUBSCRIBE_TRACKS が request stream の先頭に届くこと: {message:?}");
                };
                peer.send_request_error(
                    tracks.request_id,
                    shiguredo_moqt::error::REQUEST_NOT_SUPPORTED,
                    0,
                    "subscribe tracks is not supported",
                )
                .await
                .expect("SUBSCRIBE_TRACKS を REQUEST_ERROR で拒否できること");
                let first = accept_subscription(&mut peer, 11, MessageParameters::new()).await;
                let second = accept_subscription(&mut peer, 12, MessageParameters::new()).await;
                let mut names = vec![first.track_name.clone(), second.track_name.clone()];
                names.sort();
                assert_eq!(
                    names,
                    vec![b"audio".to_vec(), b"video-bad".to_vec()],
                    "authInfo が利用不可の映像 track と authInfo が無い音声 track の双方を --subscribe-tracks のフォールバックで購読すること"
                );
                for subscribe in [&first, &second] {
                    assert_eq!(
                        authorization_tokens(&subscribe.parameters),
                        vec![
                            AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                            AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                        ],
                        "フォールバックの {:?} 購読は URL の cat_tokens を使うこと",
                        String::from_utf8_lossy(&subscribe.track_name)
                    );
                }
                let sap = accept_subscription(&mut peer, 13, MessageParameters::new()).await;
                assert_eq!(
                    sap.track_name,
                    b"sap-timeline".to_vec(),
                    "SAP Type timeline を購読すること"
                );
                assert_eq!(
                    authorization_tokens(&sap.parameters),
                    vec![
                        AuthorizationToken::cat_use_value(&[0x01, 0x02, 0x03]),
                        AuthorizationToken::cat_use_value(&[0xfb, 0xff]),
                    ],
                    "SAP Type timeline の購読も URL の cat_tokens を使うこと"
                );
                ready_tx.send(()).expect("テストへ準備完了を通知できること");
                peer.recv_close_code()
                    .await
                    .expect("shutdown の CONNECTION_CLOSE を観測できること")
            });

            ready_rx.await.expect("peer の準備が完了すること");
            pipeline.finish().await.expect("run が正常終了すること");
            assert_eq!(
                peer.await.expect("peer のタスクが panic しないこと"),
                0,
                "shutdown は NO_ERROR (0) で接続を閉じること"
            );
        })
        .await;
    }
}
