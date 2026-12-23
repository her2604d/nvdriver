/* Exercise the probe's sequence callback with software decoder creation. */
#define main media_probe_main
#include "../../tools/cuda_nvdec_nvenc_bitstream_parity.c"
#undef main

static unsigned int create_count;

static CUresult create_decoder(CUvideodecoder *decoder, CUVIDDECODECREATEINFO_L *info) {
    (void)info;
    create_count++;
    *decoder = &create_count;
    return 0;
}

int main(void) {
    const int codecs[] = {CUDA_VIDEO_CODEC_H264, CUDA_VIDEO_CODEC_HEVC};
    int failures = 0;
    for (size_t c = 0; c < sizeof(codecs) / sizeof(codecs[0]); c++) {
        CUVIDEOFORMAT_L encoded = {
            .codec = codecs[c], .chroma_format = CUDA_VIDEO_CHROMA_420,
            .coded_width = FRAME_W, .coded_height = FRAME_H, .min_num_decode_surfaces = 6
        };
        for (int changed = 0; changed <= 6; changed++) {
            DecodeState state = {.p_createDec = create_decoder, .expected_codec = codecs[c]};
            CUVIDEOFORMAT_L sequence = encoded;
            create_count = 0;
            if (cb_sequence(&state, &encoded) != 6 || create_count != 1) return 1;
            switch (changed) {
            case 1: sequence.coded_width /= 2; break;
            case 2: sequence.coded_height /= 2; break;
            case 3: sequence.chroma_format = 3; break; /* 4:4:4 */
            case 4: sequence.bit_depth_luma_minus8 = 2; break;
            case 5: sequence.bit_depth_chroma_minus8 = 2; break;
            case 6: sequence.codec = codecs[1 - c]; break;
            }
            if (changed) {
                DecodeState fresh = {.p_createDec = create_decoder, .expected_codec = codecs[c]};
                if (cb_sequence(&fresh, &sequence) || fresh.last_err == 0 || fresh.dec) failures++;
            }
            int accepted = cb_sequence(&state, &sequence) != 0;
            if (accepted != (changed == 0) || (state.last_err == 0) != accepted ||
                create_count != 1 || state.width != FRAME_W || state.height != FRAME_H) {
                fprintf(stderr, "codec=%d change=%d accepted=%d error=%d\n",
                        encoded.codec, changed, accepted, state.last_err);
                failures++;
            }
        }
    }
    return failures ? 1 : 0;
}
