//! Offline Bilibili creator-center category catalogs.
//!
//! Snapshot of the visible `typelist` from `/x/vupre/web/archive/pre` and
//! the `type_list` from `/x/vupre/web/archive/human/type2/list`.

use serde::Serialize;

/// A Bilibili category ID and its display name in the Chinese creator center.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BilibiliCategory {
    pub id: u16,
    pub name: &'static str,
}

/// A traditional category and its selectable subcategories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BilibiliCategoryGroup {
    pub category: BilibiliCategory,
    pub children: &'static [BilibiliCategory],
}

const fn category(id: u16, name: &'static str) -> BilibiliCategory {
    BilibiliCategory { id, name }
}

/// Traditional categories. Use a child's ID for the archive `tid`.
pub static LEGACY_CATEGORIES: &[BilibiliCategoryGroup] = &[
    BilibiliCategoryGroup {
        category: category(160, "生活"),
        children: &[
            category(138, "搞笑"),
            category(254, "亲子"),
            category(250, "出行"),
            category(251, "三农"),
            category(239, "家居房产"),
            category(161, "手工"),
            category(162, "绘画"),
            category(21, "日常"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(4, "游戏"),
        children: &[
            category(17, "单机游戏"),
            category(65, "网络游戏"),
            category(172, "手机游戏"),
            category(171, "电子竞技"),
            category(173, "桌游棋牌"),
            category(136, "音游"),
            category(121, "GMV"),
            category(19, "Mugen"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(5, "娱乐"),
        children: &[
            category(241, "娱乐杂谈"),
            category(262, "CP安利"),
            category(263, "颜值安利"),
            category(242, "娱乐粉丝创作"),
            category(264, "娱乐资讯"),
            category(137, "明星综合"),
            category(71, "综艺"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(36, "知识"),
        children: &[
            category(201, "科学科普"),
            category(124, "社科·法律·心理"),
            category(228, "人文历史"),
            category(207, "财经商业"),
            category(208, "校园学习"),
            category(209, "职业职场"),
            category(229, "设计·创意"),
            category(122, "野生技能协会"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(181, "影视"),
        children: &[
            category(182, "影视杂谈"),
            category(183, "影视剪辑"),
            category(260, "影视整活"),
            category(259, "AI影像"),
            category(184, "预告·资讯"),
            category(85, "小剧场"),
            category(256, "短片"),
            category(261, "影视综合"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(3, "音乐"),
        children: &[
            category(28, "原创音乐"),
            category(29, "音乐现场"),
            category(31, "翻唱"),
            category(59, "演奏"),
            category(243, "乐评盘点"),
            category(30, "VOCALOID·UTAU"),
            category(193, "MV"),
            category(266, "音乐粉丝饭拍"),
            category(265, "AI音乐"),
            category(267, "电台"),
            category(244, "音乐教学"),
            category(130, "音乐综合"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(1, "动画"),
        children: &[
            category(24, "MAD·AMV"),
            category(25, "MMD·3D"),
            category(47, "同人·手书"),
            category(257, "配音"),
            category(210, "模玩·周边"),
            category(86, "特摄"),
            category(253, "动漫杂谈"),
            category(27, "综合"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(155, "时尚"),
        children: &[
            category(157, "美妆护肤"),
            category(252, "仿妆cos"),
            category(158, "穿搭"),
            category(159, "时尚潮流"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(211, "美食"),
        children: &[
            category(76, "美食制作"),
            category(212, "美食侦探"),
            category(213, "美食测评"),
            category(214, "田园美食"),
            category(215, "美食记录"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(223, "汽车"),
        children: &[
            category(258, "汽车知识科普"),
            category(227, "购车攻略"),
            category(247, "新能源车"),
            category(245, "赛车"),
            category(246, "改装玩车"),
            category(240, "摩托车"),
            category(248, "房车"),
            category(176, "汽车生活"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(234, "运动"),
        children: &[
            category(235, "篮球"),
            category(249, "足球"),
            category(164, "健身"),
            category(236, "竞技体育"),
            category(237, "运动文化"),
            category(238, "运动综合"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(188, "科技"),
        children: &[
            category(95, "数码"),
            category(230, "软件应用"),
            category(231, "计算机技术"),
            category(232, "科工机械"),
            category(233, "极客DIY"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(217, "动物圈"),
        children: &[
            category(218, "喵星人"),
            category(219, "汪星人"),
            category(222, "小宠异宠"),
            category(221, "野生动物"),
            category(220, "动物二创"),
            category(75, "动物综合"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(129, "舞蹈"),
        children: &[
            category(20, "宅舞"),
            category(154, "舞蹈综合"),
            category(255, "颜值·网红舞"),
            category(198, "街舞"),
            category(199, "明星舞蹈"),
            category(200, "国风舞蹈"),
            category(156, "舞蹈教程"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(167, "国创"),
        children: &[
            category(153, "国产动画"),
            category(168, "国产原创相关"),
            category(169, "布袋戏"),
            category(170, "资讯"),
            category(195, "动态漫·广播剧"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(119, "鬼畜"),
        children: &[
            category(22, "鬼畜调教"),
            category(26, "音MAD"),
            category(126, "人力VOCALOID"),
            category(216, "鬼畜剧场"),
            category(127, "教程演示"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(177, "纪录片"),
        children: &[
            category(37, "人文·历史"),
            category(178, "科学·探索·自然"),
            category(179, "军事"),
            category(180, "社会·美食·旅行"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(13, "番剧"),
        children: &[
            category(51, "资讯"),
            category(152, "官方延伸"),
            category(32, "完结动画"),
            category(33, "连载动画"),
        ],
    },
    BilibiliCategoryGroup {
        category: category(11, "电视剧"),
        children: &[category(185, "国产剧")],
    },
    BilibiliCategoryGroup {
        category: category(23, "电影"),
        children: &[category(147, "国产电影")],
    },
];

/// New creator-center classes. These IDs are used as `human_type2` in the web form.
pub static CONTENT_CATEGORIES: &[BilibiliCategory] = &[
    category(1001, "影视"),
    category(1002, "娱乐"),
    category(1003, "音乐"),
    category(1004, "舞蹈"),
    category(1005, "动画"),
    category(1006, "绘画"),
    category(1007, "鬼畜"),
    category(1008, "游戏"),
    category(1009, "资讯"),
    category(1010, "知识"),
    category(1011, "人工智能"),
    category(1012, "科技数码"),
    category(1013, "汽车"),
    category(1014, "时尚美妆"),
    category(1015, "家装房产"),
    category(1016, "户外潮流"),
    category(1017, "健身"),
    category(1018, "体育运动"),
    category(1019, "手工"),
    category(1020, "美食"),
    category(1021, "小剧场"),
    category(1022, "旅游出行"),
    category(1023, "三农"),
    category(1024, "动物"),
    category(1025, "亲子"),
    category(1026, "健康"),
    category(1027, "情感"),
    category(1029, "vlog"),
    category(1030, "生活兴趣"),
    category(1031, "生活经验"),
];
