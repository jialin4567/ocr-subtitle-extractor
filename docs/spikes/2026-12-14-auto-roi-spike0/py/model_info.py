import onnx, sys, collections
for p in sys.argv[1:]:
    m=onnx.load(p)
    g=m.graph
    print("====",p.split('/')[-1])
    for i in g.input:
        t=i.type.tensor_type
        dims=[d.dim_param or d.dim_value for d in t.shape.dim]
        print(" INPUT",i.name,t.elem_type,dims)
    for o in g.output:
        t=o.type.tensor_type
        dims=[d.dim_param or d.dim_value for d in t.shape.dim]
        print(" OUTPUT",o.name,t.elem_type,dims)
    ops=collections.Counter(n.op_type for n in g.node)
    print(" OPS",dict(sorted(ops.items())))
    print(" opset",[(o.domain,o.version) for o in m.opset_import])
